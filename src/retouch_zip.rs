use crate::image_generation::{IMAGE_TOO_LARGE, MAX_ORIGINAL_BYTES};
use crate::image_input;
use image::{imageops::FilterType, ImageFormat, ImageReader, Limits};
use serenity::all::{
    ComponentInteraction, ComponentInteractionDataKind, Http, Message, Permissions,
};
use serenity::builder::{
    CreateAllowedMentions, CreateAttachment, CreateMessage, EditInteractionResponse,
};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use zip::write::SimpleFileOptions;

const CACHE_DIR: &str = ".knownsphere_retouch_exports";
const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
// An archive has one stored entry and needs space for its headers.
const MAX_ZIP_BYTES: usize = MAX_ORIGINAL_BYTES + 1024;
// A ZIP reply is a regular message, without the earlier interaction's file limit.
// Even with multipart headers the complete archive fits one 25 MiB request.
const ZIP_PART_BYTES: usize = crate::export::MAX_FILE_BYTES;
const PNG_NAME: &str = "retouched-photo.png";
const ZIP_NAME: &str = "retouched-photo.zip";
pub const EXPORT_BUTTON: &str = "retouch-export-zip";
const LEGACY_UPLOAD_FAILED: &str =
    "I couldn't attach the retouched photo. Reply directly with `export to zip` within 24 hours to download the original.";
pub const PHOTO_UPLOAD_FAILED: &str =
    "I saved the original but couldn't attach the photo. Press **Export ZIP** for a private download or reply directly with `export to zip` to share it here within 24 hours.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OriginalKey {
    pub guild: u64,
    pub channel: u64,
    pub message: u64,
    pub requester: u64,
}

#[derive(Clone, Copy)]
pub enum InputRole {
    Source,
    Reference,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditOutcome {
    Delivered,
    UploadUnconfirmed,
    PreviewFailed,
    ResultTooLarge,
    ProcessingFailed,
}

pub fn is_export_request(text: &str) -> bool {
    let mut words = text.split_whitespace();
    if !words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("export"))
    {
        return false;
    }
    let format = match words.next() {
        Some(word) if word.eq_ignore_ascii_case("to") => words.next(),
        other => other,
    };
    format.is_some_and(|word| word.eq_ignore_ascii_case("zip")) && words.next().is_none()
}

pub fn export_key(message: &Message, result: &Message, bot_id: u64) -> Option<OriginalKey> {
    let guild = message.guild_id?;
    let retouched = matches!(
        result.content.as_str(),
        PHOTO_UPLOAD_FAILED | LEGACY_UPLOAD_FAILED | IMAGE_TOO_LARGE
    ) || result
        .attachments
        .iter()
        .any(|file| file.filename == PNG_NAME);
    if message.author.bot
        || bot_id == 0
        || result.author.id.get() != bot_id
        || result.channel_id != message.channel_id
        || result.guild_id.is_some_and(|id| id != guild)
        || crate::direct_reply_id(message) != Some(result.id)
        || !retouched
    {
        return None;
    }
    Some(OriginalKey {
        guild: guild.get(),
        channel: message.channel_id.get(),
        message: result.id.get(),
        requester: message.author.id.get(),
    })
}

fn button_key(button: &ComponentInteraction, bot_id: u64) -> Option<OriginalKey> {
    let guild = button.guild_id?;
    let result = &button.message;
    if bot_id == 0
        || button.data.custom_id != EXPORT_BUTTON
        || !matches!(button.data.kind, ComponentInteractionDataKind::Button)
        || result.author.id.get() != bot_id
        || result.channel_id != button.channel_id
        || result.guild_id.is_some_and(|id| id != guild)
    {
        return None;
    }
    // No member or file IDs come from the button's custom ID.
    Some(OriginalKey {
        guild: guild.get(),
        channel: button.channel_id.get(),
        message: result.id.get(),
        requester: crate::component_user_id(button),
    })
}

pub fn log_export(outcome: &'static str) {
    eprintln!(
        "{}",
        serde_json::json!({"event":"retouch_zip", "outcome":outcome})
    );
}

#[derive(Clone, Copy)]
enum Destination<'a> {
    Reply(&'a Message),
    Private(&'a ComponentInteraction),
}

impl Destination<'_> {
    async fn send(
        self,
        http: &Http,
        text: &str,
        files: Vec<CreateAttachment>,
    ) -> crate::BotResult<Message> {
        let mentions = CreateAllowedMentions::new().replied_user(false);
        match self {
            Self::Reply(message) => {
                let reply = CreateMessage::new()
                    .content(text)
                    .reference_message(message)
                    .allowed_mentions(mentions)
                    .add_files(files);
                crate::finish_send(message.channel_id.send_message(http, reply)).await
            }
            Self::Private(button) => {
                let mut reply = EditInteractionResponse::new()
                    .content(text)
                    .allowed_mentions(mentions);
                for file in files {
                    reply = reply.new_attachment(file);
                }
                crate::finish_send(button.edit_response(http, reply)).await
            }
        }
    }

    async fn upload(self, http: &Http, archive: Vec<u8>) -> crate::BotResult<Message> {
        let limit = match self {
            Self::Private(button) => button.attachment_size_limit as usize,
            Self::Reply(_) => MAX_ZIP_BYTES,
        };
        let part_size = ZIP_PART_BYTES.min(limit);
        if part_size == 0 || archive.len() > part_size * crate::export::MAX_REPLY_ATTACHMENTS {
            return Err(Box::new(serenity::Error::Other(
                "ZIP exceeds the reply's file limits",
            )));
        }
        let archive = if archive.len() <= limit {
            let backup = (archive.len() > part_size).then(|| archive.clone());
            let file = CreateAttachment::bytes(archive, ZIP_NAME);
            let result = self
                .send(
                    http,
                    "Here's the original retouched photo in a ZIP.",
                    vec![file],
                )
                .await;
            // A timeout may have delivered the file already. Only retry a definite size rejection.
            match (backup, result) {
                (Some(bytes), Err(error)) if crate::is_size_rejection(&error) => bytes,
                (_, result) => return result,
            }
        } else {
            archive
        };
        let parts = archive
            .chunks(part_size)
            .enumerate()
            .map(|(index, bytes)| {
                CreateAttachment::bytes(bytes, format!("{ZIP_NAME}.{:03}", index + 1))
            })
            .collect();
        self.send(http, "The ZIP was too large for one file. Download every part into the same folder and open `retouched-photo.zip.001` with 7-Zip.", parts).await
    }
}

#[derive(Clone)]
pub struct Cache {
    root: PathBuf,
}

impl Default for Cache {
    fn default() -> Self {
        Self::new(CACHE_DIR.into())
    }
}

impl Cache {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub async fn export_button(
        &self,
        http: &Http,
        button: &ComponentInteraction,
        bot_id: u64,
    ) -> crate::BotResult<()> {
        let Some(key) = button_key(button, bot_id) else {
            button
                .create_response(
                    http,
                    crate::ephemeral_notice("I couldn't verify this retouch."),
                )
                .await?;
            return Ok(());
        };
        if button.attachment_size_limit == 0
            || button
                .app_permissions
                .is_some_and(|p| !p.contains(Permissions::ATTACH_FILES))
        {
            button
                .create_response(
                    http,
                    crate::ephemeral_notice("I need permission to attach files here."),
                )
                .await?;
            return Ok(());
        }
        button.defer_ephemeral(http).await?;
        self.export(http, Destination::Private(button), key).await
    }

    pub async fn export_reply(
        &self,
        http: &Http,
        message: &Message,
        key: OriginalKey,
    ) -> crate::BotResult<()> {
        self.export(http, Destination::Reply(message), key).await
    }

    async fn export(
        &self,
        http: &Http,
        target: Destination<'_>,
        key: OriginalKey,
    ) -> crate::BotResult<()> {
        let notice = match self.load_zip(key).await {
            Ok(Some(archive)) => match target.upload(http, archive).await {
                Ok(sent) => {
                    log_export(if sent.attachments.len() > 1 {
                        "delivered_in_parts"
                    } else {
                        "delivered"
                    });
                    return Ok(());
                }
                Err(_) => {
                    log_export("upload_failed");
                    "I couldn't attach the ZIP here."
                }
            },
            Ok(None) => {
                log_export("unavailable");
                "The original is available to the member who requested the retouch for 24 hours."
            }
            Err(error) => {
                log_export("read_failed");
                eprintln!("Could not build the retouch ZIP: {error}");
                "I couldn't read the original retouched photo."
            }
        };
        target.send(http, notice, Vec::new()).await?;
        Ok(())
    }

    pub async fn prepare_input(
        &self,
        key: OriginalKey,
        role: InputRole,
        bytes: Vec<u8>,
    ) -> Result<String, &'static str> {
        image_input::check_download_size(bytes.len() as u64)?;
        let extension = match image::guess_format(&bytes) {
            Ok(ImageFormat::Png) => "png",
            Ok(ImageFormat::Jpeg) => "jpg",
            Ok(ImageFormat::WebP) => "webp",
            _ => return Err("I couldn't read this as a PNG, JPEG, or WebP photo."),
        };
        let role = match role {
            InputRole::Source => "source",
            InputRole::Reference => "reference",
        };
        let path = self
            .path_for(key)
            .with_extension(format!("{role}.{extension}"));
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let url = image_input::prepare_url(&bytes, image_input::MAX_EDIT_BYTES)?;
            if let Err(error) = cache.write_private(&path, &bytes) {
                eprintln!("Could not save the retouch {role} for audit: {error}");
            }
            Ok(url)
        })
        .await
        .map_err(|_| "I couldn't prepare the photo for retouching.")?
    }

    pub async fn record_outcome(&self, key: OriginalKey, request: u64, outcome: AuditOutcome) {
        let cache = self.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let original = cache.path_for(key);
            let event = serde_json::json!({
                "event":"retouch_result", "outcome":outcome, "original_saved":original.is_file()
            });
            eprintln!("{event}");
            let path = original.with_extension("audit.json");
            let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
                "guild_id": key.guild.to_string(),
                "channel_id": key.channel.to_string(),
                "requester_id": key.requester.to_string(),
                "request_message_id": request.to_string(),
                "result_message_id": key.message.to_string(),
                "recorded_at_unix": time::OffsetDateTime::now_utc().unix_timestamp(),
                "outcome": outcome,
            }))?;
            bytes.push(b'\n');
            cache.write_private(&path, &bytes)
        })
        .await
        .map_err(io::Error::other)
        .and_then(|result| result);
        if let Err(error) = saved {
            eprintln!("Could not save the retouch audit record: {error}");
        }
    }

    pub async fn prepare_photo(
        &self,
        key: OriginalKey,
        png: Vec<u8>,
        upload_limit: usize,
    ) -> Result<(String, CreateAttachment, bool), &'static str> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || {
            let saved = cache.save_original(key, &png);
            let cached = saved.is_ok();
            let export = match saved {
                Ok(()) => {
                    "Press **Export ZIP** for a private download of the original, or reply directly with `export to zip` to share it here. Available for 24 hours."
                }
                Err(error) => {
                    eprintln!("Could not cache the retouched photo: {error}");
                    "ZIP export is unavailable for this result."
                }
            };
            let (photo, caption) = if png.len() <= upload_limit {
                (png, "Here's your retouched photo.")
            } else {
                let preview = preview_png(&png, upload_limit).map_err(|reason| {
                    eprintln!("Could not prepare a retouch preview: {reason}");
                    if cached {
                        PHOTO_UPLOAD_FAILED
                    } else {
                        reason
                    }
                })?;
                (preview, "Here's a smaller preview of your retouched photo.")
            };
            Ok((
                format!("{caption} {export}"),
                CreateAttachment::bytes(photo, PNG_NAME),
                cached,
            ))
        })
        .await
        .map_err(|_| "I couldn't prepare the retouched photo.")?
    }

    pub async fn load_zip(&self, key: OriginalKey) -> io::Result<Option<Vec<u8>>> {
        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.archive(key, SystemTime::now()))
            .await
            .map_err(io::Error::other)?
    }

    pub fn start_cleanup(&self) {
        let cache = self.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(CLEANUP_INTERVAL);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                let cache = cache.clone();
                let result = tokio::task::spawn_blocking(move || cache.prune(SystemTime::now()))
                    .await
                    .map_err(io::Error::other)
                    .and_then(|result| result);
                if let Err(error) = result {
                    eprintln!("Could not clean the retouch cache: {error}");
                }
            }
        });
    }

    fn path_for(&self, key: OriginalKey) -> PathBuf {
        self.root.join(format!(
            "{}-{}-{}-{}.png",
            key.guild, key.channel, key.message, key.requester
        ))
    }

    fn save_original(&self, key: OriginalKey, png: &[u8]) -> io::Result<()> {
        check_png_size(png.len())?;
        self.write_private(&self.path_for(key), png)
    }

    fn write_private(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        create_private_dir(&self.root)?;
        let mut temp = path.as_os_str().to_owned();
        temp.push(".tmp");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn archive(&self, key: OriginalKey, now: SystemTime) -> io::Result<Option<Vec<u8>>> {
        if !is_cache_directory(&self.root)? {
            return Ok(None);
        }
        let path = self.path_for(key);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !metadata.is_file() || expired(&metadata, now)? {
            return Ok(None);
        }
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut png = Vec::new();
        file.take(MAX_ORIGINAL_BYTES as u64 + 1)
            .read_to_end(&mut png)?;
        zip_original(&png).map(Some)
    }

    fn prune(&self, now: SystemTime) -> io::Result<()> {
        if !is_cache_directory(&self.root)? {
            return Ok(());
        }
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let filename = entry.file_name();
            if !filename.to_str().is_some_and(is_cache_file) {
                continue;
            }
            if let Err(error) = remove_expired(&entry.path(), now) {
                if error.kind() != io::ErrorKind::NotFound {
                    eprintln!("Could not remove an expired retouch original: {error}");
                }
            }
        }
        Ok(())
    }
}

fn preview_png(png: &[u8], limit: usize) -> Result<Vec<u8>, &'static str> {
    let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let failed = "I couldn't prepare a smaller preview of the retouched photo.";
    let image = reader.decode().map_err(|_| failed)?;
    let mut side = image.width().max(image.height());
    let mut size = png.len();
    // PNG size varies with detail. Estimate the new pixel count, then check
    // actual bytes. Always resample from the original to avoid cumulative blur.
    for _ in 0..4 {
        let scale = (limit as f64 / size as f64).sqrt() * 0.95;
        side = ((f64::from(side) * scale) as u32).max(1);
        // The filtered resizer uses a full-width floating-point buffer. For very
        // large inputs, thumbnailing averages pixels without that allocation.
        let preview = if image.width() * image.height() > 4096 * 4096 {
            image.thumbnail(side, side)
        } else {
            image.resize(side, side, FilterType::Triangle)
        };
        let mut bytes = Vec::new();
        preview
            .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
            .map_err(|_| failed)?;
        if bytes.len() <= limit {
            return Ok(bytes);
        }
        if side == 1 {
            break;
        }
        size = bytes.len();
    }
    Err(IMAGE_TOO_LARGE)
}

fn is_cache_directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::other("Retouch cache path is not a directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    let builder = DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    match builder.create(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if is_cache_directory(path)? {
                Ok(())
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

fn is_cache_file(name: &str) -> bool {
    let name = name.strip_suffix(".tmp").unwrap_or(name);
    let Some((stem, suffix)) = name.split_once('.') else {
        return false;
    };
    if !matches!(suffix, "png" | "audit.json")
        && !matches!(
            suffix.split_once('.'),
            Some(("source" | "reference", "png" | "jpg" | "webp"))
        )
    {
        return false;
    }
    let mut ids = stem.split('-');
    (0..4).all(|_| {
        ids.next()
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
    }) && ids.next().is_none()
}

fn expired(metadata: &fs::Metadata, now: SystemTime) -> io::Result<bool> {
    Ok(now.duration_since(metadata.modified()?).unwrap_or_default() >= RETENTION)
}

fn remove_expired(path: &Path, now: SystemTime) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_file() && expired(&metadata, now)? {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn check_png_size(size: usize) -> io::Result<()> {
    if size == 0 || size > MAX_ORIGINAL_BYTES {
        return Err(io::Error::other(
            "Retouched PNG exceeds the cache size limit or is empty",
        ));
    }
    Ok(())
}

fn zip_original(png: &[u8]) -> io::Result<Vec<u8>> {
    check_png_size(png.len())?;
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::with_capacity(png.len() + 1024)));
    writer.start_file(
        PNG_NAME,
        SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )?;
    writer.write_all(png)?;
    let bytes = writer.finish()?.into_inner();
    if bytes.len() > MAX_ZIP_BYTES {
        return Err(io::Error::other(
            "Retouch ZIP exceeds the upload size limit",
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempCache(PathBuf);

    impl TempCache {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            Self(std::env::temp_dir().join(format!(
                "knowsphere-{}-retouch-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )))
        }

        fn cache(&self) -> Cache {
            Cache::new(self.0.clone())
        }
    }

    impl Drop for TempCache {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn key() -> OriginalKey {
        OriginalKey {
            guild: 1,
            channel: 2,
            message: 3,
            requester: 4,
        }
    }

    fn photo(format: ImageFormat) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::new(2, 1)
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    async fn exported_png(cache: &Cache) -> Vec<u8> {
        let archive = cache.load_zip(key()).await.unwrap().unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(archive)).unwrap();
        assert_eq!(zip.len(), 1);
        let mut exported = Vec::new();
        zip.by_name("retouched-photo.png")
            .unwrap()
            .read_to_end(&mut exported)
            .unwrap();
        exported
    }

    #[test]
    fn only_an_exact_phrase_and_direct_bot_retouch_are_export_candidates() {
        use serenity::all::{ChannelId, GuildId, MessageId, UserId};

        assert!(is_export_request("  EXPORT to zip  "));
        assert!(is_export_request("  export ZIP  "));
        assert!(!is_export_request("How do I export to zip?"));
        assert!(!is_export_request("export to zip please"));
        assert!(!is_export_request("export zip please"));
        assert!(!is_export_request("export my zip"));
        let mut result = Message::default();
        result.author.id = UserId::new(42);
        result.id = MessageId::new(3);
        result.channel_id = ChannelId::new(2);
        result.attachments.push(
            serde_json::from_value(serde_json::json!({
                "id":5, "filename":"retouched-photo.png", "size":69,
                "url":"https://cdn.discordapp.com/attachments/photo.png",
                "proxy_url":"https://media.discordapp.net/attachments/photo.png"
            }))
            .unwrap(),
        );
        let mut reply = Message::default();
        reply.guild_id = Some(GuildId::new(1));
        reply.channel_id = result.channel_id;
        reply.author.id = UserId::new(4);
        assert!(export_key(&reply, &result, 42).is_none());
        reply.message_reference = Some((&result).into());
        assert_eq!(export_key(&reply, &result, 42), Some(key()));
        assert!(export_key(&reply, &result, 99).is_none());
        result.guild_id = Some(GuildId::new(99));
        assert!(export_key(&reply, &result, 42).is_none());
        result.guild_id = None;
        result.channel_id = ChannelId::new(88);
        assert!(export_key(&reply, &result, 42).is_none());
        result.channel_id = reply.channel_id;
        result.attachments[0].filename = "generated-image.png".to_owned();
        assert!(export_key(&reply, &result, 42).is_none());
        result.attachments.clear();
        result.content = PHOTO_UPLOAD_FAILED.to_owned();
        assert_eq!(export_key(&reply, &result, 42), Some(key()));
        result.content = "I couldn't attach the retouched photo. Reply directly with `export to zip` within 24 hours to download the original.".to_owned();
        assert_eq!(export_key(&reply, &result, 42), Some(key()));
        result.content = "The generated image was too large to attach to Discord.".to_owned();
        assert_eq!(export_key(&reply, &result, 42), Some(key()));
        assert!(export_key(&reply, &result, 99).is_none());
    }

    #[tokio::test]
    async fn audit_inputs_keep_their_bytes_and_stay_out_of_the_zip() {
        let temp = TempCache::new();
        let cache = temp.cache();
        let source = photo(ImageFormat::Jpeg);
        let style = photo(ImageFormat::WebP);
        for (role, bytes, mime, suffix) in [
            (
                InputRole::Source,
                source.as_slice(),
                "image/jpeg",
                "source.jpg",
            ),
            (
                InputRole::Reference,
                style.as_slice(),
                "image/webp",
                "reference.webp",
            ),
        ] {
            let data = cache
                .prepare_input(key(), role, bytes.to_vec())
                .await
                .unwrap();
            assert_eq!(data, crate::forum::data_url(mime, bytes));
            let path = temp.0.join(format!("1-2-3-4.{suffix}"));
            assert_eq!(fs::read(&path).unwrap(), bytes);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        assert!(temp.cache().load_zip(key()).await.unwrap().is_none());
        cache.save_original(key(), b"edited PNG").unwrap();
        cache
            .record_outcome(key(), 9, AuditOutcome::Delivered)
            .await;
        assert_eq!(exported_png(&temp.cache()).await, b"edited PNG");
        let source_path = temp.0.join("1-2-3-4.source.jpg");
        let old = SystemTime::now() - Duration::from_secs(86_401);
        OpenOptions::new()
            .write(true)
            .open(&source_path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let restarted = temp.cache();
        assert_eq!(exported_png(&restarted).await, b"edited PNG");
        restarted.prune(SystemTime::now()).unwrap();
        assert!(!source_path.exists());
        assert!(temp.0.join("1-2-3-4.reference.webp").is_file());
        assert!(temp.0.join("1-2-3-4.audit.json").is_file());
        assert!(restarted.path_for(key()).is_file());
    }

    #[tokio::test]
    async fn a_failed_edit_keeps_the_input_and_private_outcome_without_a_zip() {
        let temp = TempCache::new();
        let cache = temp.cache();
        let mut source = Vec::new();
        image::RgbImage::new(1, 1)
            .write_to(&mut Cursor::new(&mut source), ImageFormat::Png)
            .unwrap();
        let request = 1234567890123456789;
        let before = time::OffsetDateTime::now_utc().unix_timestamp();
        let url = cache
            .prepare_input(key(), InputRole::Source, source.clone())
            .await
            .unwrap();
        assert_eq!(url, crate::forum::data_url("image/png", &source));
        cache
            .record_outcome(key(), request, AuditOutcome::ProcessingFailed)
            .await;
        assert_eq!(fs::read(temp.0.join("1-2-3-4.source.png")).unwrap(), source);
        let record_path = temp.0.join("1-2-3-4.audit.json");
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        let recorded = record["recorded_at_unix"].as_i64().unwrap();
        assert!((before..=time::OffsetDateTime::now_utc().unix_timestamp()).contains(&recorded));
        assert_eq!(
            record,
            serde_json::json!({
                "guild_id":"1", "channel_id":"2", "requester_id":"4",
                "request_message_id":"1234567890123456789", "result_message_id":"3",
                "recorded_at_unix":recorded, "outcome":"processing_failed"
            })
        );
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 2);
        assert!(temp.cache().load_zip(key()).await.unwrap().is_none());
        temp.cache()
            .prune(SystemTime::now() + Duration::from_secs(86_401))
            .unwrap();
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn an_edit_at_the_openai_file_boundary_uses_a_smaller_copy_and_keeps_the_original() {
        let temp = TempCache::new();
        let mut source = Vec::new();
        image::RgbaImage::from_pixel(8, 4, image::Rgba([10, 20, 30, 128]))
            .write_to(&mut Cursor::new(&mut source), ImageFormat::Png)
            .unwrap();
        source.resize(50_000_000, 0);
        let url = temp
            .cache()
            .prepare_input(key(), InputRole::Reference, source)
            .await
            .unwrap();
        let encoded = url.strip_prefix("data:image/png;base64,").unwrap();
        let copy = crate::plot::base64_decode(encoded).unwrap();
        assert!(copy.len() < 50_000_000);
        let image = image::load_from_memory(&copy).unwrap().into_rgba8();
        assert_eq!(image.dimensions(), (8, 4));
        assert_eq!(image.get_pixel(0, 0).0, [10, 20, 30, 128]);
        assert_eq!(
            fs::metadata(temp.0.join("1-2-3-4.reference.png"))
                .unwrap()
                .len(),
            50_000_000
        );
    }

    #[tokio::test]
    async fn rejected_or_corrupt_inputs_are_never_saved() {
        let temp = TempCache::new();
        for bytes in [
            vec![],
            b"text".to_vec(),
            photo(ImageFormat::Gif),
            b"\x89PNG\r\n\x1a\n".to_vec(),
        ] {
            assert!(temp
                .cache()
                .prepare_input(key(), InputRole::Source, bytes)
                .await
                .is_err());
        }
        assert!(!temp.0.exists());
    }

    #[tokio::test]
    async fn a_retouch_over_eight_mib_can_be_delivered_and_exported_unchanged() {
        let temp = TempCache::new();
        let original = vec![0x42; 9 * 1024 * 1024];
        let (caption, attachment, cached) = temp
            .cache()
            .prepare_photo(key(), original.clone(), original.len())
            .await
            .unwrap();
        assert!(cached);
        assert!(caption.contains("export to zip"));
        assert!(attachment.data == original);
        assert!(exported_png(&temp.cache()).await == original);
    }

    #[tokio::test]
    async fn an_oversized_retouch_gets_a_smaller_png_but_exports_the_original() {
        use rand::{RngCore, SeedableRng};
        let temp = TempCache::new();
        let mut pixels = image::RgbaImage::new(256, 128);
        rand::rngs::StdRng::seed_from_u64(42).fill_bytes(pixels.as_mut());
        let mut original = Vec::new();
        pixels
            .write_to(&mut Cursor::new(&mut original), image::ImageFormat::Png)
            .unwrap();
        let limit = 32 * 1024;
        assert!(original.len() > limit);
        let (caption, attachment, cached) = temp
            .cache()
            .prepare_photo(key(), original.clone(), limit)
            .await
            .unwrap();
        assert!(cached);
        assert!(caption.contains("preview"));
        assert!(caption.contains("export to zip"));
        assert_eq!(attachment.filename, "retouched-photo.png");
        assert!(attachment.data.len() <= limit);
        let preview = image::load_from_memory(&attachment.data).unwrap();
        assert!(preview.color().has_alpha());
        assert!(preview.width() > 1 && preview.width() < 256);
        assert!(preview.width().abs_diff(2 * preview.height()) <= 1);
        assert!(exported_png(&temp.cache()).await == original);
    }

    #[tokio::test]
    async fn an_impossible_preview_offers_zip_only_when_the_original_was_saved() {
        let temp = TempCache::new();
        let mut original = Vec::new();
        image::RgbImage::new(1, 1)
            .write_to(&mut Cursor::new(&mut original), ImageFormat::Png)
            .unwrap();
        let cache = temp.cache();
        let notice = cache
            .prepare_photo(key(), original.clone(), 1)
            .await
            .unwrap_err();
        assert_eq!(notice, PHOTO_UPLOAD_FAILED);
        assert!(notice.contains("Export ZIP"));
        assert_eq!(exported_png(&cache).await, original);
        let blocked = Cache::new(cache.path_for(key()));
        let notice = blocked.prepare_photo(key(), original, 1).await.unwrap_err();
        assert!(!notice.contains("export to zip"));
    }

    #[tokio::test]
    async fn an_unwritable_cache_keeps_the_png_available_for_delivery() {
        let temp = TempCache::new();
        fs::create_dir(&temp.0).unwrap();
        let blocked = temp.0.join("file");
        fs::write(&blocked, b"existing").unwrap();
        let png = b"original output".to_vec();
        let cache = Cache::new(blocked);
        let source = photo(ImageFormat::Jpeg);
        let url = cache
            .prepare_input(key(), InputRole::Source, source.clone())
            .await
            .unwrap();
        assert_eq!(url, crate::forum::data_url("image/jpeg", &source));
        let (caption, attachment, cached) =
            cache.prepare_photo(key(), png.clone(), 1024).await.unwrap();
        assert!(!cached);
        assert!(caption.contains("ZIP export is unavailable"));
        assert_eq!(attachment.filename, "retouched-photo.png");
        assert_eq!(attachment.data, png);
    }

    fn zip_button() -> serenity::all::ComponentInteraction {
        use serenity::all::{ChannelId, GuildId, MessageId, User, UserId};
        let mut message = Message::default();
        message.guild_id = Some(GuildId::new(1));
        message.channel_id = ChannelId::new(2);
        message.id = MessageId::new(3);
        message.author.id = UserId::new(42);
        message.author.bot = true;
        message.content = PHOTO_UPLOAD_FAILED.into();
        let mut user = User::default();
        user.id = UserId::new(4);
        serde_json::from_value(serde_json::json!({
            "id": 100, "application_id": 42, "guild_id": 1, "channel_id": 2,
            "data":{"component_type":2, "custom_id":"retouch-export-zip"},
            "user":user, "message":message, "token":"mock", "version":1,
            "locale":"en-US", "entitlements":[], "attachment_size_limit":8388608
        }))
        .unwrap()
    }

    #[test]
    fn a_zip_button_requires_a_verified_result_in_the_same_guild_and_channel() {
        use serenity::all::{ChannelId, GuildId};
        let mut button = zip_button();
        assert_eq!(button_key(&button, 42), Some(key()));
        assert!(button_key(&button, 0).is_none());
        assert!(button_key(&button, 100).is_none());
        button.guild_id = None;
        assert!(button_key(&button, 42).is_none());
        button.guild_id = Some(GuildId::new(99));
        assert!(button_key(&button, 42).is_none());
        button.guild_id = Some(GuildId::new(1));
        button.channel_id = ChannelId::new(99);
        assert!(button_key(&button, 42).is_none());
        button.channel_id = ChannelId::new(2);
        button.data.custom_id = "retouch-export-zip:4".into();
        assert!(button_key(&button, 42).is_none());
    }

    #[tokio::test]
    async fn zip_button_sends_a_private_download_only_to_the_original_requester() {
        let temp = TempCache::new();
        temp.cache().save_original(key(), b"finished PNG").unwrap();
        let mut button = zip_button();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("test-token")
            .application_id(serenity::all::ApplicationId::new(42))
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        for requester in [4, 5] {
            button.user.id = serenity::all::UserId::new(requester);
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let ack = crate::tests::read_model_request(&mut socket).await.unwrap();
                assert_eq!(ack["type"], 5);
                assert_eq!(ack["data"]["flags"], 64);
                crate::tests::send_model_response(&mut socket, 204, "").await;
                let (mut socket, _) = listener.accept().await.unwrap();
                let sent = crate::tests::read_http_request(&mut socket).await;
                crate::tests::send_model_response(
                    &mut socket,
                    200,
                    &serde_json::to_string(&Message::default()).unwrap(),
                )
                .await;
                sent
            };
            let cache = temp.cache();
            let (sent, delivery) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(3), server),
                cache.export_button(&http, &button, 42)
            );
            delivery.unwrap();
            let sent = sent.unwrap();
            assert!(sent.starts_with(b"PATCH "));
            if requester == 4 {
                let start = sent.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
                assert!(sent[start..].starts_with(&zip_original(b"finished PNG").unwrap()));
            } else {
                let text = String::from_utf8_lossy(&sent);
                assert!(text.contains("member who requested"));
                assert!(!text.contains("retouched-photo.zip"));
            }
        }
    }

    async fn zip_server(
        statuses: &'static [u16],
    ) -> (serenity::http::Http, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("test-token")
            .application_id(serenity::all::ApplicationId::new(42))
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        let server = tokio::spawn(async move {
            let mut last = Vec::new();
            for &status in statuses {
                let (mut socket, _) =
                    tokio::time::timeout(Duration::from_secs(3), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                last = crate::tests::read_http_request_up_to(&mut socket, 25 * 1024 * 1024).await;
                let body = if status == 413 {
                    r#"{"code":40005,"message":"Request entity too large"}"#.to_owned()
                } else {
                    serde_json::to_string(&Message::default()).unwrap()
                };
                crate::tests::send_model_response(&mut socket, status, &body).await;
            }
            last
        });
        (http, server)
    }

    #[tokio::test]
    async fn a_zip_rejected_for_size_is_delivered_in_joinable_parts() {
        let (http, server) = zip_server(&[413, 200]).await;
        let archive = zip_original(&vec![0xa5; 9 * 1024 * 1024]).unwrap();
        let mut reply = Message::default();
        reply.channel_id = serenity::all::ChannelId::new(2);
        Destination::Reply(&reply)
            .upload(&http, archive.clone())
            .await
            .unwrap();
        let sent = server.await.unwrap();
        assert_archive_parts(&sent, &archive, 8 * 1024 * 1024);
    }

    #[tokio::test]
    async fn a_zip_button_uses_the_current_file_limit_without_retrying_the_full_zip() {
        let (http, server) = zip_server(&[200]).await;
        let mut button = zip_button();
        button.attachment_size_limit = 1024;
        let archive = zip_original(&vec![0x53; 2048]).unwrap();
        Destination::Private(&button)
            .upload(&http, archive.clone())
            .await
            .unwrap();
        let sent = server.await.unwrap();
        assert_archive_parts(&sent, &archive, 1024);
    }

    #[tokio::test]
    async fn an_impossible_zip_button_limit_is_rejected_before_sending() {
        let mut button = zip_button();
        let http = serenity::http::HttpBuilder::new("test-token")
            .application_id(button.application_id)
            .proxy("http://127.0.0.1:1")
            .ratelimiter_disabled(true)
            .build();
        for limit in [0, 1] {
            button.attachment_size_limit = limit;
            let error = Destination::Private(&button)
                .upload(&http, zip_original(b"original").unwrap())
                .await
                .unwrap_err();
            assert!(matches!(*error, serenity::Error::Other(_)));
        }
    }

    fn assert_archive_parts(sent: &[u8], archive: &[u8], part_bytes: usize) {
        let mut remaining = sent;
        for (index, bytes) in archive.chunks(part_bytes).enumerate() {
            let filename = format!("filename=\"retouched-photo.zip.{:03}\"", index + 1);
            let header = remaining
                .windows(filename.len())
                .position(|w| w == filename.as_bytes())
                .unwrap();
            let body = remaining[header..]
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .unwrap();
            remaining = remaining[header + body + 4..].strip_prefix(bytes).unwrap();
        }
    }

    #[tokio::test]
    async fn a_failed_discord_upload_leaves_the_original_available() {
        let (http, server) = zip_server(&[413]).await;
        let temp = TempCache::new();
        let cache = temp.cache();
        cache.save_original(key(), b"original").unwrap();
        let archive = cache.load_zip(key()).await.unwrap().unwrap();
        let mut reply = Message::default();
        reply.channel_id = serenity::all::ChannelId::new(2);
        assert!(Destination::Reply(&reply)
            .upload(&http, archive.clone())
            .await
            .is_err());
        server.await.unwrap();
        assert_eq!(cache.load_zip(key()).await.unwrap(), Some(archive));
    }

    #[test]
    fn archive_survives_restart_and_contains_exactly_the_original() {
        let temp = TempCache::new();
        let png = crate::plot::base64_decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC").unwrap();
        temp.cache().save_original(key(), &png).unwrap();
        let cache = temp.cache();
        let bytes = cache.archive(key(), SystemTime::now()).unwrap().unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(zip.len(), 1);
        let mut file = zip.by_name("retouched-photo.png").unwrap();
        let mut extracted = Vec::new();
        file.read_to_end(&mut extracted).unwrap();
        assert_eq!(extracted, png);
        assert_eq!(file.compression(), zip::CompressionMethod::Stored);
    }

    #[test]
    fn an_export_requires_the_original_guild_channel_message_and_requester() {
        let temp = TempCache::new();
        let cache = temp.cache();
        cache.save_original(key(), b"original").unwrap();
        for wrong in [
            OriginalKey { guild: 8, ..key() },
            OriginalKey {
                channel: 8,
                ..key()
            },
            OriginalKey {
                message: 8,
                ..key()
            },
            OriginalKey {
                requester: 8,
                ..key()
            },
        ] {
            assert!(cache.archive(wrong, SystemTime::now()).unwrap().is_none());
        }
    }

    #[test]
    fn cleanup_expires_audit_inputs_and_partial_writes_whole_day_after_each_save() {
        let temp = TempCache::new();
        let cache = temp.cache();
        fs::create_dir(&temp.0).unwrap();
        let audit_files = [
            "1-2-3-4.source.jpg",
            "1-2-3-4.reference.png",
            "1-2-3-4.source.webp.tmp",
            "1-2-3-4.reference.webp.tmp",
            "1-2-3-4.audit.json",
            "1-2-3-4.audit.json.tmp",
        ];
        let unrelated = [
            "1-2-3-4.unknown.png",
            "1-2-3-4.source.txt",
            "1-2-3-4.reference.png.bak",
            "1-2-3-4.json",
            "bad-2-3-4.source.jpg",
        ];
        let saved_at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for name in audit_files.iter().chain(&unrelated) {
            File::create(temp.0.join(name))
                .unwrap()
                .set_modified(saved_at)
                .unwrap();
        }
        let expires = saved_at + Duration::from_secs(86_400);
        cache.prune(expires - Duration::from_secs(1)).unwrap();
        for name in audit_files {
            assert!(temp.0.join(name).exists(), "{name}");
        }
        cache.prune(expires).unwrap();
        for name in audit_files {
            assert!(!temp.0.join(name).exists(), "{name}");
        }
        for name in unrelated {
            assert!(temp.0.join(name).exists(), "{name}");
        }
    }

    #[test]
    fn cleanup_removes_expired_originals_and_leaves_other_files() {
        let temp = TempCache::new();
        let cache = temp.cache();
        cache.save_original(key(), b"original").unwrap();
        std::fs::write(temp.0.join("other.txt"), b"unrelated").unwrap();
        let now = SystemTime::now();
        assert!(cache.archive(key(), now).unwrap().is_some());
        let expired = now + Duration::from_secs(24 * 60 * 60);
        assert!(cache.archive(key(), expired).unwrap().is_none());
        cache.prune(expired).unwrap();
        assert!(!cache.path_for(key()).exists());
        assert!(temp.0.join("other.txt").exists());
    }

    #[test]
    fn the_largest_original_fits_with_its_zip_headers() {
        let mut png = vec![0xa5; 24 * 1024 * 1024];
        let archive = zip_original(&png).unwrap();
        assert!(archive.len() > png.len());
        assert!(archive.len() <= MAX_ZIP_BYTES);
        assert!(archive.len() < 25 * 1024 * 1024);
        png.push(0);
        assert!(zip_original(&png).is_err());
    }
}
