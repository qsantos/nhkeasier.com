use std::any::Any;
use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::Hasher;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use askama::Template;
use axum::{
    Router,
    body::{Body, Bytes},
    extract,
    http::{HeaderMap, Response, StatusCode, header},
    response::{Html, IntoResponse, Redirect},
    routing::get,
};
use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use serde::Deserialize;
use sqlx::{FromRow, sqlite::SqliteRow};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::services::{ServeDir, ServeFile};
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::TraceLayer;

use edict2::{DEINFLECT_DATA, SubEdictCreator, SubEnamdictCreator};

use crate::update::STORIES_GENERATION;
use crate::{DEBUG, JST, Story};

/// Versions of the static files, used in their URLs so that browsers fetch them again when they
/// change
pub struct StaticVersions {
    /// also covers the deinflection rules, since scripts.js uses its version to fetch them
    pub scripts: String,
    pub style: String,
}

pub static STATIC_VERSIONS: LazyLock<StaticVersions> = LazyLock::new(|| {
    // NOTE: do not panic, since error pages need this too
    let read = |path| {
        std::fs::read(path).unwrap_or_else(|e| {
            tracing::warn!("failed to read static file {path}: {e}");
            Vec::new()
        })
    };
    StaticVersions {
        scripts: hash_contents(&[
            &read("nhkeasier/static/scripts.js"),
            DEINFLECT_DATA.as_bytes(),
        ]),
        style: hash_contents(&[&read("nhkeasier/static/style.css")]),
    }
});

fn hash_contents(contents: &[&[u8]]) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    for content in contents {
        hasher.write(content);
    }
    format!("{:016x}", hasher.finish())
}

static REMOVE_HTML_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("<.*?>").expect("invalid REMOVE_HTML_REGEX"));

#[derive(Template)]
#[template(path = "web/message.html")]
struct MessageTemplate<'a> {
    title: &'a str,
    description: Option<&'a str>,
    image: Option<&'a str>,
    heading: &'a str,
    message: &'a str,
}

#[derive(Template)]
#[template(path = "web/about.html")]
struct AboutTemplate<'a> {
    title: &'a str,
    description: Option<&'a str>,
    image: Option<&'a str>,
    heading: &'a str,
}

#[derive(Template)]
#[template(path = "web/contact.html")]
struct ContactTemplate<'a> {
    title: &'a str,
    description: Option<&'a str>,
    image: Option<&'a str>,
    heading: &'a str,
}

#[derive(Template)]
#[template(path = "web/epub-form.html")]
struct EpubFormTemplate<'a> {
    title: &'a str,
    description: Option<&'a str>,
    image: Option<&'a str>,
    heading: &'a str,
    min_date: NaiveDate,
    max_date: NaiveDate,
}

#[derive(Template)]
#[template(path = "web/index.html")]
struct ArchiveTemplate<'a> {
    title: &'a str,
    description: Option<&'a str>,
    image: Option<&'a str>,
    heading: &'a str,
    stories: Vec<Story<'a>>,
    previous_day: Option<NaiveDate>,
    date: NaiveDate,
    next_day: Option<NaiveDate>,
    edict: Option<&'a str>,
    enamdict: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "web/story.html")]
struct StoryTemplate<'a> {
    title: &'a str,
    description: Option<&'a str>,
    image: Option<&'a str>,
    heading: &'a str,
    story: &'a Story<'a>,
    previous_news_id: Option<i64>,
    next_news_id: Option<i64>,
    edict: Option<&'a str>,
    enamdict: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "web/feed.rss", escape = "xml")]
struct FeedTemplate<'a> {
    stories: Vec<Story<'a>>,
    furiganas: bool,
    /// publication of the latest story; not the time of rendering, so that the feed only changes
    /// when the stories do, and its ETag with it
    last_build_date: Option<String>,
}

fn simple_message<'a>(title: &'a str, message: &'a str) -> Html<String> {
    Html(
        MessageTemplate {
            title,
            description: None,
            image: None,
            heading: title,
            message,
        }
        .render()
        .expect("failed to render message.html template"),
    )
}

async fn handle_not_found() -> (StatusCode, Html<String>) {
    (
        StatusCode::NOT_FOUND,
        simple_message(
            "Page Not Found",
            "Sorry, we could not find the page you requested. Maybe the URL \
            you followed is incomplete, or the document has been moved. If you ended up here by \
            following a link within NHK Easier, please \
            <a href=\"https://github.com/qsantos/nhkeasier.com/issues/new?title=Page%20Not%20Found&body=I%20encountered%20a%20page%20not%20found%20while%20visiting%20%3CREPLACE%20WITH%20THE%20URL%20WHERE%20YOU%20SAW%20THE%20ERROR%3E.%20I%20got%20there%20by%20following%20a%20link%20on%20%3CREPLACE%20WITH%20THE%20URL%20FROM%20WHERE%20YOU%20GOT%20THERE%3E.\">\
            report by opening an issue on GitHub</a> or send an email to \
            <a href=\"mailto:contact@nhkeasier.com?subject=Page%20Not%20Found&body=I%20encountered%20a%20page%20not%20found%20while%20visiting%20%3CREPLACE%20WITH%20THE%20URL%20WHERE%20YOU%20SAW%20THE%20ERROR%3E.%20I%20got%20there%20by%20following%20a%20link%20on%20%3CREPLACE%20WITH%20THE%20URL%20FROM%20WHERE%20YOU%20GOT%20THERE%3E.\">\
            contact@nhkeasier.com</a>.",
        ),
    )
}

fn handle_panic(_err: Box<dyn Any + Send + 'static>) -> Response<Body> {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        // do not let browsers or caches keep the error
        [(header::CACHE_CONTROL, "no-store")],
        simple_message(
            "Server Error",
            "Sorry, something went very wrong on the server and we were not \
            able to display the requested document. Please \
            <a href=\"https://github.com/qsantos/nhkeasier.com/issues/new?title=Server%20Error&body=I%20encountered%20a%20server%20error%20while%20visiting%20%3CREPLACE%20WITH%20THE%20URL%20WHERE%20YOU%20SAW%20THE%20ERROR%3E.\">\
            report by opening an issue on GitHub</a> or send an email to \
            <a href=\"mailto:contact@nhkeasier.com?subject=Server%20Error&body=I%20encountered%20a%20server%20error%20while%20visiting%20%3CREPLACE%20WITH%20THE%20URL%20WHERE%20YOU%20SAW%20THE%20ERROR%3E.\">\
            contact@nhkeasier.com</a>.",
        ),
    )
        .into_response()
}

fn remove_all_html(content: &str) -> Cow<'_, str> {
    REMOVE_HTML_REGEX.replace_all(content, "")
}

async fn epub_form(extract::State(state): extract::State<Arc<State>>) -> impl IntoResponse {
    #[derive(FromRow)]
    struct MinMaxDate {
        min: NaiveDateTime,
        max: NaiveDateTime,
    }
    let MinMaxDate { min, max } = sqlx::query_as!(
        MinMaxDate,
        "SELECT MIN(published) as 'min!: _', MAX(published) as 'max!: _' FROM nhkeasier_story"
    )
    .fetch_one(&state.pool)
    .await
    .expect("failed to query database for min and max dates");
    Html(
        EpubFormTemplate {
            title: &format!("Generate an EPUB {min:?} {max:?}"),
            description: None,
            image: None,
            heading: "Generate an EPUB",
            min_date: min.date(),
            max_date: max.date(),
        }
        .render()
        .expect("failed to render web-form.html template"),
    )
}

async fn serve_epub(
    query: HashMap<String, String>,
    rows: Vec<SqliteRow>,
    title: &str,
    filename: &str,
) -> Response<Body> {
    if rows.is_empty() {
        return handle_not_found().await.into_response();
    }
    let stories: Vec<Story> = rows
        .iter()
        .map(|row| Story::from_row(row).expect("failed to convert row into Story"))
        .collect();

    // NOTE: cannot stream because ZipWriter requires Seek
    let mut buf = Vec::new();
    let output = std::io::Cursor::new(&mut buf);
    let with_furigana = query.contains_key("furigana");
    let with_images = query.contains_key("images");
    let with_cjk_font = query.contains_key("cjk-font");
    crate::make_epub(
        &stories,
        title,
        output,
        with_furigana,
        with_images,
        with_cjk_font,
    )
    .await;

    (
        [
            (header::CONTENT_TYPE, "application/epub+zip"),
            (
                header::CONTENT_DISPOSITION,
                &format!("attachment; filename={filename}"),
            ),
        ],
        buf,
    )
        .into_response()
}

async fn epub_all(
    extract::State(state): extract::State<Arc<State>>,
    extract::Query(query): extract::Query<HashMap<String, String>>,
) -> Response<Body> {
    let rows = sqlx::query("SELECT * FROM nhkeasier_story ORDER BY published ASC")
        .fetch_all(&state.pool)
        .await
        .expect("failed to query database for day stories");
    let title = "NHK Easier stories";
    let filename = "nhkeasier.epub";
    serve_epub(query, rows, title, filename).await
}

async fn epub_year(
    extract::State(state): extract::State<Arc<State>>,
    extract::Path(year): extract::Path<u32>,
    extract::Query(query): extract::Query<HashMap<String, String>>,
) -> Response<Body> {
    let rows =
        sqlx::query("SELECT * FROM nhkeasier_story WHERE published LIKE printf('%04d-%%-%%', $1) ORDER BY published ASC")
            .bind(year)
            .fetch_all(&state.pool)
            .await
            .expect("failed to query database for day stories");
    let title = format!("NHK Easier stories of {year}");
    let filename = format!("nhkeasier-{year:04}.epub");
    serve_epub(query, rows, &title, &filename).await
}

async fn epub_month(
    extract::State(state): extract::State<Arc<State>>,
    extract::Path((year, month)): extract::Path<(i32, u32)>,
    extract::Query(query): extract::Query<HashMap<String, String>>,
) -> Response<Body> {
    let Ok(parsed_month) = chrono::Month::try_from(month as u8) else {
        return handle_not_found().await.into_response();
    };
    let rows =
        sqlx::query("SELECT * FROM nhkeasier_story WHERE published LIKE printf('%04d-%02d-%%', $1, $2) ORDER BY published ASC")
            .bind(year)
            .bind(month)
            .fetch_all(&state.pool)
            .await
            .expect("failed to query database for day stories");
    let title = format!("NHK Easier stories of {} {year}", parsed_month.name());
    let filename = format!("nhkeasier-{year:04}-{month:02}.epub");
    serve_epub(query, rows, &title, &filename).await
}

async fn archive(
    extract::State(state): extract::State<Arc<State>>,
    maybe_ymd: Option<extract::Path<(i32, u32, u32)>>,
) -> impl IntoResponse {
    let date = if let Some(extract::Path((year, month, day))) = maybe_ymd {
        let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
            return (
                StatusCode::BAD_REQUEST,
                simple_message(
                    "Bad request",
                    &format!(
                        "{year}-{month}-{day} is not a valid date. \
                        You might have stumbled there my mistyping the URL; please double-check!"
                    ),
                ),
            );
        };
        date
    } else {
        let maybe_dt = sqlx::query_scalar!("SELECT max(published) FROM nhkeasier_story")
            .fetch_one(&state.pool)
            .await
            .expect("failed to query database for max(published)");
        let dt = maybe_dt.as_ref().expect("database is empty");
        NaiveDateTime::parse_from_str(dt, "%Y-%m-%d %H:%M:%S")
            .expect("failed to parse published column from database")
            .date()
    };
    let tomorrow = date + Duration::days(1);

    let rows =
        sqlx::query("SELECT * FROM nhkeasier_story WHERE $1 <= published AND published < $2")
            .bind(date)
            .bind(tomorrow)
            .fetch_all(&state.pool)
            .await
            .expect("failed to query database for day stories");
    let stories: Vec<Story> = rows
        .iter()
        .map(|row| Story::from_row(row).expect("failed to convert row into Story"))
        .collect();
    if stories.is_empty() {
        return handle_not_found().await;
    }

    // find previous and next days with stories
    let previous_day = sqlx::query_scalar!(
        "
            SELECT published
            FROM nhkeasier_story
            WHERE published < $1
            ORDER BY published DESC
            LIMIT 1
        ",
        date,
    )
    .fetch_optional(&state.pool)
    .await
    .expect("failed to query database for previous day")
    .map(|dt| dt.date());
    let next_day = sqlx::query_scalar!(
        "
            SELECT published
            FROM nhkeasier_story
            WHERE published >= $1
            ORDER BY published ASC
            LIMIT 1
        ",
        tomorrow,
    )
    .fetch_optional(&state.pool)
    .await
    .expect("failed to query database for next day")
    .map(|dt| dt.date());

    let story = stories
        .iter()
        .find(|story| story.image.is_some())
        .unwrap_or_else(|| stories.first().expect("day stories should not be empty"));

    let content = hoverable_text(&stories);

    let edict = state.sub_edict_creator.from(&content);
    let start = Instant::now();
    let edict = edict.join("\n");
    tracing::debug!("edict joined in {:?}", start.elapsed());

    let enamdict = state
        .sub_enamdict_creator
        .from(&content, &state.sub_edict_creator);
    let start = Instant::now();
    let enamdict = enamdict.join("\n");
    tracing::debug!("enamdict joined in {:?}", start.elapsed());

    let start = Instant::now();
    let html = ArchiveTemplate {
        title: "Easier Japanese Practice",
        description: story
            .content
            .map(|content| remove_all_html(content))
            .as_deref(),
        image: story.image,
        heading: &format!("Stories on {}", date.format("%Y-%m-%d")),
        previous_day,
        date,
        next_day,
        edict: Some(&edict),
        enamdict: Some(&enamdict),
        stories,
    }
    .render()
    .expect("failed to render index.html template");
    tracing::debug!("template index.html rendered in {:?}", start.elapsed());

    (StatusCode::OK, Html(html))
}

async fn story(
    extract::State(state): extract::State<Arc<State>>,
    extract::Path(id): extract::Path<i64>,
) -> impl IntoResponse {
    let maybe_row = sqlx::query("SELECT * FROM nhkeasier_story WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .expect("failed to query database for specific story");
    let Some(row) = maybe_row else {
        return handle_not_found().await;
    };
    let story = Story::from_row(&row).expect("failed to convert row to Story");

    // find ids of previous and next stories
    // dt = story.published.strftime('%Y-%m-%d %H:%M:%S')
    let dt = story.published;
    let previous_news_id = sqlx::query_scalar!(
        "
            SELECT id
            FROM nhkeasier_story
            WHERE (published, id) < ($1, $2)
            ORDER BY published DESC, id DESC
            LIMIT 1
        ",
        dt,
        id,
    )
    .fetch_optional(&state.pool)
    .await
    .expect("failed to query database for previous story");
    let next_news_id = sqlx::query_scalar!(
        "
            SELECT id
            FROM nhkeasier_story
            WHERE (published, id) > ($1, $2)
            ORDER BY published ASC, id ASC
            LIMIT 1
        ",
        dt,
        id,
    )
    .fetch_optional(&state.pool)
    .await
    .expect("failed to query database for next story");

    let content = hoverable_text(std::slice::from_ref(&story));

    let edict = state.sub_edict_creator.from(&content);
    let start = Instant::now();
    let edict = edict.join("\n");
    tracing::debug!("edict joined in {:?}", start.elapsed());

    let enamdict = state
        .sub_enamdict_creator
        .from(&content, &state.sub_edict_creator);
    let start = Instant::now();
    let enamdict = enamdict.join("\n");
    tracing::debug!("enamdict joined in {:?}", start.elapsed());

    let start = Instant::now();
    let html = StoryTemplate {
        title: story.title,
        description: story
            .content
            .map(|content| remove_all_html(content))
            .as_deref(),
        image: story.image,
        heading: "Single Story",
        previous_news_id,
        next_news_id,
        edict: Some(&edict),
        enamdict: Some(&enamdict),
        story: &story,
    }
    .render()
    .expect("failed to render story.html template");
    tracing::debug!("template story.html rendered in {:?}", start.elapsed());

    (StatusCode::OK, Html(html))
}

/// The text of the stories that can be hovered, to build their sub-dictionaries; the titles are
/// displayed and hoverable too
fn hoverable_text(stories: &[Story]) -> String {
    let mut text = String::new();
    for story in stories {
        text.push_str(story.title);
        text.push('\n');
        if let Some(content) = story.content {
            text.push_str(content);
            text.push('\n');
        }
    }
    text
}

async fn random(extract::State(state): extract::State<Arc<State>>) -> impl IntoResponse {
    let maybe_id: Option<u64> =
        sqlx::query_scalar("SELECT id FROM nhkeasier_story WHERE id >= (ABS(RANDOM()) % (SELECT MAX(id) FROM nhkeasier_story)) + 1 LIMIT 1")
            .fetch_optional(&state.pool)
            .await
            .expect("failed to query database for specific story");
    let redirect = if let Some(id) = maybe_id {
        Redirect::to(&format!("/story/{id}/"))
    } else {
        Redirect::to("/")
    };
    // the redirect is different every time, so browsers and caches must not store it
    ([(header::CACHE_CONTROL, "no-store")], redirect)
}

async fn deinflect() -> impl IntoResponse {
    // the URL is versioned (see STATIC_VERSIONS)
    (
        [(header::CACHE_CONTROL, "public, max-age=31536000, immutable")],
        DEINFLECT_DATA,
    )
}

async fn about() -> impl IntoResponse {
    Html(
        AboutTemplate {
            title: "About",
            description: None,
            image: None,
            heading: "About",
        }
        .render()
        .expect("failed to render about.html template"),
    )
}

async fn contact() -> impl IntoResponse {
    Html(
        ContactTemplate {
            title: "Contact",
            description: None,
            image: None,
            heading: "Contact",
        }
        .render()
        .expect("failed to render contact.html template"),
    )
}

#[derive(Clone, Debug, Deserialize)]
struct ContactForm {
    from_email: String,
    subject: String,
    message: String,
}

async fn contact_send(form: extract::Form<ContactForm>) -> impl IntoResponse {
    crate::send_email_async(
        &form.subject,
        form.message.to_string(),
        Some(&form.from_email),
    )
    .await;
    Redirect::to("/contact/sent/")
}

async fn contact_sent() -> impl IntoResponse {
    simple_message(
        "Message Sent",
        "Thank you for your feedback. We will take your message under \
        consideration as soon as possible.",
    )
}

/// The feed is fetched often (mostly by feed readers and crawlers), but only changes when stories
/// are updated: render it once per update, and answer conditional requests with 304 Not Modified
#[derive(Default)]
pub struct FeedCache {
    /// indexed by whether the feed has furiganas
    variants: Mutex<[Option<CachedFeed>; 2]>,
}

#[derive(Clone)]
struct CachedFeed {
    /// value of `STORIES_GENERATION` before the stories were read
    generation: u64,
    etag: String,
    last_modified: String,
    content: Bytes,
}

async fn render_feed(pool: &sqlx::Pool<sqlx::Sqlite>, furiganas: bool) -> String {
    let rows =
        sqlx::query("SELECT * FROM nhkeasier_story ORDER BY published DESC, id DESC LIMIT 50")
            .fetch_all(pool)
            .await
            .expect("failed to query database for last stories");
    let stories: Vec<Story> = rows
        .iter()
        .map(|row| Story::from_row(row).expect("failed to convert row to Story"))
        .collect();
    let last_build_date = stories
        .iter()
        .map(|story| story.published)
        .max()
        .map(|published| JST.from_utc_datetime(&published).to_rfc2822());
    FeedTemplate {
        stories,
        furiganas,
        last_build_date,
    }
    .render()
    .expect("failed to render feed.rss template")
}

async fn cached_feed(state: &State, furiganas: bool) -> CachedFeed {
    // read before the stories, so that an update that ends while rendering makes the next request
    // render again
    let generation = STORIES_GENERATION.load(Ordering::Acquire);
    let variant = usize::from(furiganas);
    let previous = state.feed_cache.variants.lock().unwrap()[variant].clone();
    if let Some(feed) = &previous
        // no update job in debug builds, so the generation would never change
        && !DEBUG
        && feed.generation == generation
    {
        return feed.clone();
    }

    let content = render_feed(&state.pool, furiganas).await;
    let etag = format!("\"{}\"", hash_contents(&[content.as_bytes()]));
    let last_modified = match previous {
        Some(previous) if previous.etag == etag => previous.last_modified,
        _ => Utc::now().format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
    };
    let feed = CachedFeed {
        generation,
        etag,
        last_modified,
        content: Bytes::from(content),
    };
    state.feed_cache.variants.lock().unwrap()[variant] = Some(feed.clone());
    feed
}

/// Whether the client already has the version of the response with this `ETag` and
/// `Last-Modified`
fn is_not_modified(headers: &HeaderMap, etag: &str, last_modified: &str) -> bool {
    // Apache's mod_deflate appends "-gzip" to the ETag of the responses it compresses, so clients
    // send it back with the suffix
    fn opaque_tag(tag: &str) -> &str {
        let tag = tag.trim();
        let tag = tag.strip_prefix("W/").unwrap_or(tag);
        let tag = tag.trim_matches('"');
        tag.strip_suffix("-gzip").unwrap_or(tag)
    }
    // If-None-Match takes precedence over If-Modified-Since (RFC 9110, section 13.1.3)
    if let Some(if_none_match) = headers.get(header::IF_NONE_MATCH) {
        let Ok(if_none_match) = if_none_match.to_str() else {
            return false;
        };
        return if_none_match
            .split(',')
            .any(|tag| tag.trim() == "*" || opaque_tag(tag) == opaque_tag(etag));
    }
    // clients send back the Last-Modified they received, so comparing the strings is enough
    headers
        .get(header::IF_MODIFIED_SINCE)
        .is_some_and(|if_modified_since| if_modified_since == last_modified)
}

async fn feed(
    extract::State(state): extract::State<Arc<State>>,
    extract::Query(query): extract::Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response<Body> {
    let feed = cached_feed(&state, !query.contains_key("no-furiganas")).await;
    let validators = [
        (header::ETAG, feed.etag.clone()),
        (header::LAST_MODIFIED, feed.last_modified.clone()),
    ];
    if is_not_modified(&headers, &feed.etag, &feed.last_modified) {
        return (StatusCode::NOT_MODIFIED, validators).into_response();
    }
    (
        [(header::CONTENT_TYPE, "application/rss+xml")],
        validators,
        feed.content,
    )
        .into_response()
}

pub struct State {
    pub pool: sqlx::Pool<sqlx::Sqlite>,
    pub sub_edict_creator: SubEdictCreator,
    pub sub_enamdict_creator: SubEnamdictCreator,
    pub feed_cache: FeedCache,
}

pub fn router(state: State) -> Router {
    let middleware = tower::ServiceBuilder::new().layer(CatchPanicLayer::custom(handle_panic));

    // pages can change (e.g. new stories), but serving them for a few minutes is fine, and lets
    // browsers and Apache (mod_cache) keep them; responses can override this
    let cache_control = SetResponseHeaderLayer::if_not_present(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("public, max-age=300"),
    );

    let tracing = TraceLayer::new_for_http()
        .make_span_with(tower_http::trace::DefaultMakeSpan::new().level(tracing::Level::INFO))
        .on_response(tower_http::trace::DefaultOnResponse::new().level(tracing::Level::INFO));

    Router::new()
        .route("/", get(archive))
        .route("/all/epub", get(epub_all))
        .route("/{year}/epub", get(epub_year))
        .route("/{year}/{month}/epub", get(epub_month))
        .route("/{year}/{month}/{day}/", get(archive))
        .route("/epub/", get(epub_form))
        .route("/story/{id}/", get(story))
        .route("/random/", get(random))
        .route("/about/", get(about))
        .route("/contact/", get(contact).post(contact_send))
        .route("/contact/sent/", get(contact_sent))
        .route("/feed/", get(feed))
        .route_service("/robots.txt", ServeFile::new("nhkeasier/static/robots.txt"))
        .route_service(
            "/favicon.ico",
            ServeFile::new("nhkeasier/static/favicon.ico"),
        )
        .route("/deinflect.dat", get(deinflect))
        .nest_service("/media", ServeDir::new("media"))
        .nest_service("/static", ServeDir::new("nhkeasier/static"))
        .fallback(handle_not_found)
        .layer(middleware)
        .layer(cache_control)
        .layer(tracing)
        .with_state(Arc::new(state))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn story<'a>(title: &'a str, content: Option<&'a str>) -> Story<'a> {
        Story {
            id: 0,
            news_id: "",
            published: NaiveDateTime::default(),
            title_with_ruby: title,
            title,
            content_with_ruby: content,
            content,
            image: None,
            voice: None,
            webpage: None,
        }
    }

    #[test]
    fn test_handle_panic_is_not_cached() {
        let response = handle_panic(Box::new(()));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[test]
    fn test_is_not_modified() {
        let etag = "\"0123456789abcdef\"";
        let last_modified = "Fri, 04 Dec 2026 21:00:00 GMT";
        let check = |name, value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(name, header::HeaderValue::from_static(value));
            is_not_modified(&headers, etag, last_modified)
        };
        assert!(!is_not_modified(&HeaderMap::new(), etag, last_modified));
        assert!(check(header::IF_NONE_MATCH, "\"0123456789abcdef\""));
        assert!(check(header::IF_NONE_MATCH, "\"0123456789abcdef-gzip\""));
        assert!(check(header::IF_NONE_MATCH, "W/\"0123456789abcdef\""));
        assert!(check(
            header::IF_NONE_MATCH,
            "\"other\", \"0123456789abcdef\""
        ));
        assert!(check(header::IF_NONE_MATCH, "*"));
        assert!(!check(header::IF_NONE_MATCH, "\"fedcba9876543210\""));
        assert!(check(
            header::IF_MODIFIED_SINCE,
            "Fri, 04 Dec 2026 21:00:00 GMT"
        ));
        assert!(!check(
            header::IF_MODIFIED_SINCE,
            "Thu, 03 Dec 2026 21:00:00 GMT"
        ));
        // If-None-Match takes precedence
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, "\"other\"".parse().unwrap());
        headers.insert(header::IF_MODIFIED_SINCE, last_modified.parse().unwrap());
        assert!(!is_not_modified(&headers, etag, last_modified));
    }

    #[test]
    fn test_hoverable_text() {
        let stories = [story("題名", Some("本文")), story("見出し", None)];
        let text = hoverable_text(&stories);
        for part in ["題名", "本文", "見出し"] {
            assert!(text.contains(part), "{part}");
        }
        // parts are separated, so that no fragment spans two of them
        assert!(!text.contains("題名本文"));
    }
}
