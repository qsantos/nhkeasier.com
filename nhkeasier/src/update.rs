use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::NaiveDate;
use regex::Regex;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use sqlx::{FromRow, Pool, Sqlite, sqlite::SqliteRow};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::time::Duration;
use tracing::Instrument;

use crate::Story;

const UPDATE_PERIOD: Duration = Duration::from_secs(3600);
const BUILD_AUTHORIZE_URL: &str = "https://news.web.nhk/tix/build_authorize?idp=a-alaz&profileType=abroad&redirect_uri=https%3A%2F%2Fnews.web.nhk%2Fnews%2Feasy%2F&entity=none&area=130&pref=13&jisx0402=13101&postal=1000001";
const STORY_LIST_URL: &str = "https://news.web.nhk/news/easy/news-list.json";

/// Incremented each time an update of the stories ends, so that what is derived from them can be
/// cached until the next one
pub static STORIES_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Increments `STORIES_GENERATION` when dropped, so even when the update panics midway
struct EndOfUpdate;

impl Drop for EndOfUpdate {
    fn drop(&mut self) {
        STORIES_GENERATION.fetch_add(1, Ordering::Release);
    }
}

static CONTENT_SELECTOR: LazyLock<scraper::Selector> =
    LazyLock::new(|| scraper::Selector::parse(".article-body").expect("invalid selector"));
static CLEAN_UP_CONTENT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("<a.*?>|<span.*?>|</a>|</span>|<p></p>").expect("invalid CLEAN_UP_CONTENT_REGEX")
});

#[derive(Debug)]
pub enum ExtractContentError {
    HttpStatus(StatusCode),
    InvalidUtf8,
    ContentNotFound,
}

#[derive(Clone, Debug, Deserialize)]
struct StoryInfo<'a> {
    // news_id and news_prearranged_time have a predefined format which should never contain
    // escapes, so we can always zero-copy parse them
    pub news_id: &'a str,
    pub news_prearranged_time: &'a str,
    // for some reason, they escape the slashes, so URLs can never be zero-copy parsed
    // TODO: https://github.com/dtolnay/request-for-implementation/issues/7
    pub news_web_image_uri: String,
    pub news_easy_image_uri: String,
    pub news_easy_voice_uri: String,
    // there might be escapes in the titles, but we might get away with zero-copy in some cases
    #[serde(borrow)]
    pub title: Cow<'a, str>,
    #[serde(borrow)]
    pub title_with_ruby: Cow<'a, str>,
}

#[derive(Clone, Debug, Deserialize)]
struct NewsList<'a>(#[serde(borrow)] [HashMap<NaiveDate, Vec<StoryInfo<'a>>>; 1]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Error {
    AuthenticationFailure,
}

#[derive(Clone, Debug, Deserialize)]
struct VoiceToken {
    token: String,
}

async fn upsert_story(pool: &Pool<Sqlite>, info: &StoryInfo<'_>) -> (bool, SqliteRow) {
    let mut rows = sqlx::query("SELECT * FROM nhkeasier_story WHERE news_id = $1")
        .bind(info.news_id)
        .fetch_all(pool)
        .await
        .expect("failed to query database for existing story");
    // TODO: make news_id UNIQUE and use ON CONFLICT
    if let Some(row) = rows.pop() {
        assert!(rows.is_empty());
        (false, row)
    } else {
        let published = crate::parse_datetime_nhk(info.news_prearranged_time);
        (true, sqlx::query("INSERT INTO nhkeasier_story (news_id, published, title_with_ruby, title) VALUES ($1, $2, $3, $4) RETURNING *")
            .bind(info.news_id)
            .bind(published.naive_utc())
            .bind(info.title_with_ruby.as_ref())
            .bind(info.title.as_ref())
            .fetch_one(pool)
            .await
            .expect("failed to create new story")
        )
    }
}

async fn download_html(client: &Client, story: &Story<'_>) -> Result<String, ExtractContentError> {
    let url = format!(
        "http://www3.nhk.or.jp/news/easy/{0}/{0}.html",
        story.news_id
    );
    tracing::debug!("downloading HTML from {url}");
    let res = client
        .get(url)
        .send()
        .await
        .expect("failed to download HTML");
    let status = res.status();
    if status != StatusCode::OK {
        return Err(ExtractContentError::HttpStatus(status));
    }
    let bytes = res.bytes().await.expect("failed to get HTML contents");
    tracing::debug!("decoding UTF-8 HTML");
    let Ok(html) = String::from_utf8(bytes.into()) else {
        return Err(ExtractContentError::InvalidUtf8);
    };
    Ok(html)
}

async fn save_content(
    pool: &Pool<Sqlite>,
    story: &Story<'_>,
    html: &str,
    content_with_ruby: &str,
    content: &str,
) {
    tracing::debug!("saving HTML to file");
    let filename = format!("html/{}.html", story.news_id);
    let mut f = tokio::fs::File::create(format!("media/{filename}"))
        .await
        .expect("failed to create file to save HTML");
    f.write_all(html.as_bytes())
        .await
        .expect("failed to save HTML");
    tracing::debug!("saving content to database");
    sqlx::query!(
        "UPDATE nhkeasier_story SET webpage = $1, content_with_ruby = $2, content = $3 WHERE id = $4",
        filename,
        content_with_ruby,
        content,
        story.id
    )
    .execute(pool)
    .await
    .expect("failed to update content (story was removed from database while updating it)");
    tracing::debug!("saved content to database");
}

fn raw_content_of_html(html: &str) -> Result<String, ExtractContentError> {
    let document = scraper::Html::parse_document(html);
    if let Some(fragment) = document.select(&CONTENT_SELECTOR).next() {
        Ok(fragment.inner_html())
    } else {
        Err(ExtractContentError::ContentNotFound)
    }
}

fn clean_up_html(content: &str) -> Cow<'_, str> {
    CLEAN_UP_CONTENT_REGEX.replace_all(content, "")
}

pub async fn extract_story_content(
    pool: &Pool<Sqlite>,
    client: &Client,
    story: &Story<'_>,
) -> Result<(), ExtractContentError> {
    if story.content_with_ruby.is_some() {
        tracing::debug!("content already present");
        return Ok(());
    }
    if let Some(webpage) = story.webpage {
        tracing::warn!("no content, but webpage is {webpage}, skipping");
        return Ok(());
    }
    let html = download_html(client, story).await?;
    tracing::debug!("extracting content");
    let raw_content = raw_content_of_html(&html)?;
    let content_with_ruby = clean_up_html(&raw_content);
    let content_with_ruby = content_with_ruby.trim();
    let content = crate::remove_ruby(content_with_ruby);
    save_content(pool, story, &html, content_with_ruby, content.as_ref()).await;
    tracing::info!("found content for story");
    Ok(())
}

async fn fetch_image_of_story(
    pool: &Pool<Sqlite>,
    client: &Client,
    info: &StoryInfo<'_>,
    story: &Story<'_>,
) {
    if story.image.is_some() {
        tracing::debug!("image already present");
        return;
    }
    let url = if !info.news_web_image_uri.is_empty() {
        info.news_web_image_uri.to_string()
    } else if !info.news_easy_image_uri.is_empty() {
        info.news_easy_image_uri.to_string()
    } else {
        format!(
            "http://www3.nhk.or.jp/news/easy/{}/{}",
            story.news_id, info.news_easy_image_uri
        )
    };
    tracing::debug!("downloading image from {url}");
    let req = client.get(url).send().await;
    let res = req.expect("failed to download image");
    if res.status() == 404 {
        tracing::info!("got 404 when downloading image");
        return;
    }
    let content = res.bytes().await.expect("failed to get image contents");
    tracing::debug!("saving image to file");
    let filename = format!("jpg/{}.jpg", story.news_id);
    let path = format!("media/{filename}");
    let mut f = tokio::fs::File::create(&path)
        .await
        .expect("failed to create file to save image");
    f.write_all(&content).await.expect("failed to save image");
    tracing::debug!("making image progressive: mogrify -interlace plane {path}");
    let output = Command::new("mogrify")
        .args(["-interlace", "plane", &path])
        .output()
        .await
        .expect("failed to call mogrify -interlace plane …");
    if !output.status.success() {
        panic!("failed to make image progressive: {output:?}");
    }
    make_image_variants(&filename).await;
    tracing::debug!("saving image to database");
    sqlx::query!(
        "UPDATE nhkeasier_story SET image = $1 WHERE id = $2",
        filename,
        story.id
    )
    .execute(pool)
    .await
    .expect("failed to update image (story was removed from database while updating it)");
    tracing::debug!("saved image to database");
    tracing::info!("found image for story");
}

/// Widths of the WebP variants of story images, as referenced in widgets/story.html
pub(crate) const IMAGE_VARIANT_WIDTHS: [u32; 2] = [640, 1280];

/// Width of the JPEG variant of story images used in EPUBs, where WebP is not widely supported
const EPUB_IMAGE_WIDTH: u32 = 640;

fn image_stem(image: &str) -> &str {
    std::path::Path::new(image)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(image)
}

/// The path of a WebP variant of a story image, relative to media/; for example:
/// jpg/k10011826461000_fGr0GsM.jpg → webp/k10011826461000_fGr0GsM-640.webp
pub(crate) fn image_variant(image: &str, width: u32) -> String {
    format!("webp/{}-{width}.webp", image_stem(image))
}

/// The path of the JPEG variant of a story image used in EPUBs, relative to media/; for example:
/// jpg/k10011826461000_fGr0GsM.jpg → epub/k10011826461000_fGr0GsM.jpg
pub(crate) fn epub_image(image: &str) -> String {
    format!("epub/{}.jpg", image_stem(image))
}

/// Make the missing variants of the image of a story, given as stored in the database (e.g.
/// jpg/{news_id}.jpg): WebP variants for pages (see image_variant), and a JPEG variant for EPUBs
/// (see epub_image)
///
/// Images are never upscaled: when the original is not wider than a variant, the variant is a hard
/// link to the previous one (or to the original). If making a variant fails, it is left missing,
/// and pages and EPUBs fall back to the original (see Story::has_image_variants).
pub async fn make_image_variants(image: &str) {
    let original = format!("media/{image}");
    let output = Command::new("identify")
        .args(["-format", "%w", &original])
        .output()
        .await
        .expect("failed to call identify");
    let Some(original_width) = String::from_utf8_lossy(&output.stdout)
        .parse::<u32>()
        .ok()
        .filter(|_| output.status.success())
    else {
        tracing::warn!("failed to get width of {original}: {output:?}");
        return;
    };
    tokio::fs::create_dir_all("media/webp")
        .await
        .expect("failed to create media/webp");
    let mut full_resolution_variant = None;
    for width in IMAGE_VARIANT_WIDTHS {
        let variant = format!("media/{}", image_variant(image, width));
        let exists = tokio::fs::try_exists(&variant)
            .await
            .expect("failed to check image variant");
        if !exists {
            if let Some(full_resolution_variant) = &full_resolution_variant {
                tracing::debug!("linking {variant} to {full_resolution_variant}");
                tokio::fs::hard_link(full_resolution_variant, &variant)
                    .await
                    .expect("failed to link image variant");
            } else {
                tracing::debug!("making image variant {variant}");
                let resize = format!("{width}x>");
                let output = Command::new("convert")
                    .args([
                        &original, "-resize", &resize, "-strip", "-quality", "75", &variant,
                    ])
                    .output()
                    .await
                    .expect("failed to call convert");
                if !output.status.success() {
                    tracing::warn!("failed to make image variant {variant}: {output:?}");
                    // do not leave a partial file
                    let _ = tokio::fs::remove_file(&variant).await;
                    return;
                }
            }
        }
        if original_width <= width && full_resolution_variant.is_none() {
            full_resolution_variant = Some(variant);
        }
    }

    let variant = format!("media/{}", epub_image(image));
    let exists = tokio::fs::try_exists(&variant)
        .await
        .expect("failed to check image variant");
    if exists {
        return;
    }
    tokio::fs::create_dir_all("media/epub")
        .await
        .expect("failed to create media/epub");
    if original_width <= EPUB_IMAGE_WIDTH {
        tracing::debug!("linking {variant} to {original}");
        tokio::fs::hard_link(&original, &variant)
            .await
            .expect("failed to link image variant");
    } else {
        tracing::debug!("making image variant {variant}");
        let resize = format!("{EPUB_IMAGE_WIDTH}x>");
        let output = Command::new("convert")
            .args([
                &original,
                "-resize",
                &resize,
                "-strip",
                "-interlace",
                "plane",
                "-quality",
                "80",
                &variant,
            ])
            .output()
            .await
            .expect("failed to call convert");
        if !output.status.success() {
            tracing::warn!("failed to make image variant {variant}: {output:?}");
            // do not leave a partial file
            let _ = tokio::fs::remove_file(&variant).await;
        }
    }
}

/// Make the missing variants of the images of all the stories (see make_image_variants)
pub async fn make_missing_image_variants(pool: &Pool<Sqlite>) {
    let images = sqlx::query_scalar!(
        r#"SELECT DISTINCT image AS "image!" FROM nhkeasier_story WHERE image != '' ORDER BY image"#
    )
    .fetch_all(pool)
    .await
    .expect("failed to query database for images");
    for (i, image) in images.iter().enumerate() {
        if i % 100 == 0 {
            tracing::info!("making image variants: {i}/{}", images.len());
        }
        make_image_variants(image).await;
    }
    tracing::info!("made image variants of {} images", images.len());
}

async fn get_voice_token(client: &Client) -> String {
    let res = client
        .get("https://mediatoken.web.nhk/v1/token")
        .send()
        .await
        .expect("failed to get voice token");
    let voice_token: VoiceToken = res
        .json()
        .await
        .expect("failed to parse voice token response");
    voice_token.token
}

async fn fetch_voice_of_story(
    pool: &Pool<Sqlite>,
    token: &str,
    info: &StoryInfo<'_>,
    story: &Story<'_>,
) {
    if story.voice.is_some() {
        tracing::debug!("voice already present");
        return;
    }
    tracing::debug!("downloading voice to file '{}'", info.news_easy_voice_uri);
    if info.news_easy_voice_uri.is_empty() {
        tracing::debug!("news_easy_voice_uri is empty");
        return;
    }
    let voiceid = info
        .news_easy_voice_uri
        .strip_suffix(".m4a")
        .expect("failed to strip suffix .m4u");
    let url = format!("https://media.vd.st.nhk/news/easy_audio/{voiceid}/index.m3u8?hdnts={token}");
    let filename = format!("mp3/{}.mp3", story.news_id);
    let path = format!("media/{filename}");
    tracing::debug!(
        "running: vlc -I dummy {url} :sout=#transcode{{acodec=mp3,ab=192}}:std{{dst={path},access=file}} vlc://quit"
    );
    let output = Command::new("vlc")
        .args([
            "-I",
            "dummy",
            &url,
            &(String::from(":sout=#transcode{acodec=mp3,ab=192}:std{dst=")
                + &path
                + ",access=file}"),
            "vlc://quit",
        ])
        .output()
        .await
        .expect("failed to call vlc -I dummy …");
    if !output.status.success() {
        panic!("failed to download voice: {output:?}");
    }
    tracing::debug!("saving voice to database");
    sqlx::query!(
        "UPDATE nhkeasier_story SET voice = $1 WHERE id = $2",
        filename,
        story.id
    )
    .execute(pool)
    .await
    .expect("failed to update voice (story was removed from database while updating it)");
    tracing::debug!("saved voice to database");
    tracing::info!("found voice for story");
}

async fn authenticate(client: &Client) {
    tracing::debug!("requesting build-authorize URL: {BUILD_AUTHORIZE_URL}");
    client
        .get("https://news.web.nhk/news/easy/")
        .send()
        .await
        .expect("failed to request NHK News Web Easy home page");
    // NOTE: reqwest automatically follows redirections
    let res = client
        .get(BUILD_AUTHORIZE_URL)
        .send()
        .await
        .expect("failed to request build-authorize URL");
    if res.status() != 200 {
        let res_fmt = format!("{res:?}");
        panic!(
            "received error when getting JWT: {res_fmt}\n{}",
            res.text().await.unwrap()
        );
    }
}

async fn update_stories(pool: &Pool<Sqlite>, client: &Client) -> Result<(), Error> {
    tracing::info!("Updating stories");
    tracing::debug!("downloading list of stories");
    let res = client
        .get(STORY_LIST_URL)
        .send()
        .await
        .expect("failed to download list of stories");
    match res.status() {
        StatusCode::OK => tracing::info!("Successfully got the list of stories"),
        status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            tracing::info!("Authentication failure: {status}");
            return Err(Error::AuthenticationFailure);
        }
        status => {
            let res_fmt = format!("{res:?}");
            panic!(
                "received {status} error when downloading list of stories: {res_fmt}\n{}",
                res.text().await.unwrap()
            );
        }
    }
    let data = res
        .text()
        .await
        .expect("failed to get contents of list of stories");
    tracing::debug!("downloaded list of stories");
    let j: NewsList = serde_json::from_str(&data).expect("failed to parse list of stories");
    let voice_token = get_voice_token(client).await;
    for stories in j.0[0].values() {
        for info in stories {
            let span = tracing::debug_span!("story", news_id = info.news_id);
            let voice_token = &voice_token;
            async move {
                tracing::debug!("info={:?}", info);
                tracing::debug!("searching story for news_id={}", info.news_id);
                let (created, row) = upsert_story(pool, info).await;
                let story = Story::from_row(&row).expect("failed to convert row into Story");
                if created {
                    tracing::info!("new story id={} for news_id={}", story.id, story.news_id);
                } else {
                    tracing::debug!("selected id={} for news_id={}", story.id, story.news_id);
                }
                if let Err(e) = extract_story_content(pool, client, &story).await {
                    tracing::warn!("failed to extract content for story id={}: {e:?}", story.id);
                }
                fetch_image_of_story(pool, client, info, &story).await;
                fetch_voice_of_story(pool, voice_token, info, &story).await;
            }
            .instrument(span)
            .await
        }
    }
    Ok(())
}

pub async fn update_loop(pool: &Pool<Sqlite>) {
    let client = Client::builder()
        .cookie_store(true)
        .user_agent("curl/8.14.1") // avoid 500 error when authenticating
        .build()
        .expect("failed to build HTTP client");
    loop {
        let end_of_update = EndOfUpdate;
        // Catch panics to avoid the situation where the server keeps running but the update job is
        // dead; the alternative would be to kill the whole process to make sure the panic is visible.
        if let Err(Error::AuthenticationFailure) = update_stories(pool, &client).await {
            authenticate(&client).await;
            // try again just once
            update_stories(pool, &client)
                .await
                .expect("failed to fetch stories after authenticating");
        }
        drop(end_of_update);
        tokio::time::sleep(UPDATE_PERIOD).await;
    }
}
