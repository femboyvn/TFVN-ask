use crate::image_generation::MAX_UPLOAD_BYTES;
use serenity::all::Message;
use serenity::builder::{CreateAllowedMentions, CreateAttachment, CreateMessage};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use zip::write::SimpleFileOptions;

const CACHE_DIR: &str = ".knownsphere_retouch_exports";
const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
// An archive has one stored entry and needs space for its headers.
const MAX_ZIP_BYTES: usize = MAX_UPLOAD_BYTES + 1024;
const PNG_NAME: &str = "retouched-photo.png";
const ZIP_NAME: &str = "retouched-photo.zip";
pub const PHOTO_UPLOAD_FAILED: &str =
    "I couldn't attach the retouched photo. Reply directly with `export to zip` within 24 hours to download the original.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OriginalKey {
    pub guild: u64,
    pub channel: u64,
    pub message: u64,
    pub requester: u64,
}

pub fn is_export_request(text: &str) -> bool {
    let mut words = text.split_whitespace();
    ["export", "to", "zip"].into_iter().all(|expected| {
        words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case(expected))
    }) && words.next().is_none()
}

pub fn export_key(message: &Message, result: &Message, bot_id: u64) -> Option<OriginalKey> {
    let guild = message.guild_id?;
    let retouched = result.content == PHOTO_UPLOAD_FAILED
        || result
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

pub async fn upload(
    http: &serenity::http::Http,
    message: &Message,
    archive: Vec<u8>,
) -> crate::BotResult<Message> {
    let body = CreateMessage::new()
        .content("Here's the original retouched photo in a ZIP.")
        .allowed_mentions(CreateAllowedMentions::new().replied_user(false))
        .reference_message(message)
        .add_file(CreateAttachment::bytes(archive, ZIP_NAME));
    crate::finish_send(message.channel_id.send_message(http, body)).await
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

    pub async fn prepare_photo(
        &self,
        key: OriginalKey,
        png: Vec<u8>,
    ) -> (&'static str, CreateAttachment, bool) {
        let cache = self.clone();
        let original = png.clone();
        let saved = tokio::task::spawn_blocking(move || cache.save_original(key, &original))
            .await
            .map_err(io::Error::other)
            .and_then(|result| result);
        let cached = saved.is_ok();
        let caption = match saved {
            Ok(()) => "Here's your retouched photo. Reply directly with `export to zip` within 24 hours to download the original.",
            Err(error) => {
                eprintln!("Could not cache the retouched photo: {error}");
                "Here's your retouched photo. ZIP export is unavailable for this result."
            }
        };
        (caption, CreateAttachment::bytes(png, PNG_NAME), cached)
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
        create_private_dir(&self.root)?;
        let path = self.path_for(key);
        let temp = path.with_extension("png.tmp");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        let written = file.write_all(png).and_then(|()| file.sync_all());
        drop(file);
        let result = written.and_then(|()| fs::rename(&temp, &path));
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
        file.take(MAX_UPLOAD_BYTES as u64 + 1)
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
    let Some(stem) = name
        .strip_suffix(".png")
        .or_else(|| name.strip_suffix(".png.tmp"))
    else {
        return false;
    };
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
    if size == 0 || size > MAX_UPLOAD_BYTES {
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

    #[test]
    fn only_an_exact_phrase_and_direct_bot_retouch_are_export_candidates() {
        use serenity::all::{ChannelId, GuildId, MessageId, UserId};

        assert!(is_export_request("  EXPORT to zip  "));
        assert!(!is_export_request("How do I export to zip?"));
        assert!(!is_export_request("export to zip please"));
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
        result.content = "I couldn't attach the retouched photo. Reply directly with `export to zip` within 24 hours to download the original.".to_owned();
        assert_eq!(export_key(&reply, &result, 42), Some(key()));
    }

    #[tokio::test]
    async fn an_unwritable_cache_keeps_the_png_available_for_delivery() {
        let temp = TempCache::new();
        fs::create_dir(&temp.0).unwrap();
        let blocked = temp.0.join("file");
        fs::write(&blocked, b"existing").unwrap();
        let png = b"original output".to_vec();
        let (caption, attachment, cached) =
            Cache::new(blocked).prepare_photo(key(), png.clone()).await;
        assert!(!cached);
        assert!(caption.contains("ZIP export is unavailable"));
        assert_eq!(attachment.filename, "retouched-photo.png");
        assert_eq!(attachment.data, png);
    }

    #[tokio::test]
    async fn a_failed_discord_upload_leaves_the_original_available() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = serenity::http::HttpBuilder::new("test-token")
            .proxy(format!("http://{}", listener.local_addr().unwrap()))
            .ratelimiter_disabled(true)
            .build();
        let server = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            crate::tests::read_http_request(&mut socket).await;
            let error = r#"{"code":40005,"message":"Request entity too large"}"#;
            socket.write_all(format!(
                "HTTP/1.1 413 Content Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",
                error.len()
            ).as_bytes()).await.unwrap();
        });
        let temp = TempCache::new();
        let cache = temp.cache();
        cache.save_original(key(), b"original").unwrap();
        let archive = cache.load_zip(key()).await.unwrap().unwrap();
        let mut reply = Message::default();
        reply.channel_id = serenity::all::ChannelId::new(2);
        assert!(upload(&http, &reply, archive.clone()).await.is_err());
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
    fn an_eight_mib_png_fits_with_its_zip_headers() {
        let archive = zip_original(&vec![0xa5; 8 * 1024 * 1024]).unwrap();
        assert!(archive.len() > 8 * 1024 * 1024);
        assert!(archive.len() <= MAX_ZIP_BYTES);
    }
}
