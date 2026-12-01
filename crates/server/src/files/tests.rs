use std::sync::Arc;

use super::sweep::sweep_slot;
use super::*;
use crate::config::{FileLimits, KvQuota};
use crate::events::NoEvents;

struct Fixture {
    dir: tempfile::TempDir,
    store: FileStore,
}

impl Fixture {
    fn new(limits: FileLimits) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("s/preview")).expect("site dirs");
        let storage = Storage::new(
            dir.path().to_path_buf(),
            KvQuota::UNLIMITED,
            u64::MAX,
            Arc::new(NoEvents),
        );
        let store = FileStore::local(storage, dir.path().to_path_buf(), limits);
        Fixture { dir, store }
    }

    fn objects(&self, slot: &str) -> PathBuf {
        sites::site_dir(self.dir.path(), slot).join("data/objects")
    }

    async fn put(&self, key: &str, bytes: &[u8]) -> Result<ObjectInfo, FileError> {
        self.put_with(key, bytes, WriteOptions::default()).await
    }

    async fn put_with(
        &self,
        key: &str,
        bytes: &[u8],
        opts: WriteOptions,
    ) -> Result<ObjectInfo, FileError> {
        self.store
            .put(
                "s",
                key,
                bytes.len() as u64,
                Body::from(bytes.to_vec()),
                opts,
            )
            .await
    }

    async fn get(&self, slot: &str, key: &str) -> Option<Vec<u8>> {
        self.store
            .read(slot, key, 0, None, u64::MAX)
            .await
            .expect("read")
            .map(|(_, b)| b)
    }

    /// Every blob file name in a slot.
    fn blob_files(&self, slot: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Ok(shards) = std::fs::read_dir(self.objects(slot)) else {
            return out;
        };
        for shard in shards.map(|e| e.expect("entry")) {
            if shard.file_name() == "tmp" {
                continue;
            }
            for f in std::fs::read_dir(shard.path()).expect("shard") {
                out.push(f.expect("entry").file_name().to_string_lossy().into_owned());
            }
        }
        out.sort();
        out
    }

    fn temp_files(&self, slot: &str) -> usize {
        std::fs::read_dir(self.objects(slot).join("tmp")).map_or(0, |rd| rd.count())
    }
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A body fed through a channel: frames arrive when the test sends them.
fn channel_body() -> (tokio::sync::mpsc::Sender<Bytes>, Body) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, io::Error>(b), rx))
    });
    (tx, Body::from_stream(stream))
}

#[test]
fn labels() {
    for (key, want) in [
        ("photos/2026/Summer 2026.JPG", "summer-2026.jpg"),
        ("a.txt", "a.txt"),
        ("dir/", "file"),
        ("照片/", "file"),
        ("...", "file"),
        ("照片.jpg", "jpg"),
        ("..hidden", "hidden"),
        ("-x", "x"),
        ("a  b!!c", "a-b-c"),
        ("UPPER_case-ok.Tar.GZ", "upper_case-ok.tar.gz"),
        ("noext", "noext"),
        ("a.", "a."),
        (
            &format!("{}.jpeg", "x".repeat(60)),
            &format!("{}.jpeg", "x".repeat(40)),
        ),
        ("a.verylongextension", "a.verylong"),
        (&"y".repeat(60), &"y".repeat(40)),
        ("a/b/../c.png", "c.png"),
    ] {
        assert_eq!(label(key), want, "{key:?}");
        let id = BlobId::new(&label(key)).expect("id");
        assert_eq!(BlobId::parse(id.as_str()), Some(id.clone()), "{key:?}");
        assert!(!id.as_str().contains('/') && id.as_str().len() <= 32 + 1 + 49);
    }
    for bad in [
        "tmp",
        "3f-x",
        "0123456789abcdef0123456789ABCDEF-x",
        "0123456789abcdef0123456789abcdef-",
        "0123456789abcdef0123456789abcdef-.x",
        "0123456789abcdef0123456789abcdef-a/b",
        "0123456789abcdef0123456789abcdef-A",
    ] {
        assert_eq!(BlobId::parse(bad), None, "{bad:?}");
    }
}

#[test]
fn keys() {
    for ok in [
        "a",
        "a/../b",
        "./x",
        "//",
        "é",
        " ",
        "+%",
        &"k".repeat(1024),
    ] {
        assert_eq!(key_problem(ok), None, "{ok:?}");
    }
    assert_eq!(key_problem("").as_deref(), Some("a key must not be empty"));
    assert_eq!(
        key_problem(&"é".repeat(513)).as_deref(),
        Some("a key is at most 1024 bytes")
    );
    for bad in ["a\nb", "\0", "x\u{7f}", "\t"] {
        assert_eq!(
            key_problem(bad).as_deref(),
            Some("a key must not contain control characters"),
            "{bad:?}"
        );
    }
    // Other Unicode controls (C1) are allowed: S3 allows them too.
    assert_eq!(key_problem("a\u{85}b"), None);
}

#[test]
fn the_url_parser_collapses_encoded_dot_segments_so_keys_go_in_the_query() {
    // Why the API takes `?key=`: in the path, `a/%2E%2E/b` would arrive as `b`.
    let url = url::Url::parse("http://h/api/x/a/%2E%2E/b?key=a%2F..%2Fb%2B+c").expect("url");
    assert_eq!(url.path(), "/api/x/b");
    let key: Vec<_> = url.query_pairs().collect();
    assert_eq!(key[0].1, "a/../b+ c");
}

#[tokio::test]
async fn round_trips_with_the_content_hash_and_a_guessed_type() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let info = f.put("photos/a b.TXT", b"hello").await.expect("put");
    assert_eq!(info.size, 5);
    assert_eq!(info.sha256, sha(b"hello"));
    assert_eq!(info.content_type, "text/plain; charset=utf-8");
    assert!(!info.public);
    assert_eq!(
        f.get("s", "photos/a b.TXT").await.as_deref(),
        Some(&b"hello"[..])
    );
    let files = f.blob_files("s");
    assert_eq!(files.len(), 1);
    assert!(files[0].ends_with("-a-b.txt"), "{files:?}");
    assert_eq!(f.temp_files("s"), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let id = BlobId::parse(&files[0]).expect("id");
        let mode = std::fs::metadata(f.objects("s").join(id.shard()).join(id.as_str()))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o222, 0, "blobs are read-only");
    }
    // Ranged reads, and an empty object.
    let (_, part) = f
        .store
        .read("s", "photos/a b.TXT", 1, Some(3), 16)
        .await
        .expect("read")
        .expect("found");
    assert_eq!(part, b"ell");
    assert!(matches!(
        f.store.read("s", "photos/a b.TXT", 0, None, 4).await,
        Err(FileError::TooLarge(4))
    ));
    assert!(matches!(
        f.store.read("s", "photos/a b.TXT", 6, None, 16).await,
        Err(FileError::BadRequest(_))
    ));
    let empty = f
        .put_with(
            "e",
            b"",
            WriteOptions {
                content_type: Some("application/x-empty".into()),
                public: Some(true),
                ..WriteOptions::default()
            },
        )
        .await
        .expect("empty");
    assert_eq!((empty.size, empty.public), (0, true));
    assert_eq!(f.get("s", "e").await.as_deref(), Some(&b""[..]));
    assert_eq!(f.get("s", "missing").await, None);
}

#[tokio::test]
async fn bodies_of_the_wrong_length_bad_digests_and_bad_keys_store_nothing() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let short = f
        .store
        .put("s", "k", 10, Body::from("12345"), WriteOptions::default())
        .await;
    assert!(
        matches!(&short, Err(FileError::BadRequest(m)) if m.contains("shorter")),
        "{short:?}"
    );
    let long = f
        .store
        .put("s", "k", 3, Body::from("12345"), WriteOptions::default())
        .await;
    assert!(
        matches!(&long, Err(FileError::BadRequest(m)) if m.contains("longer")),
        "{long:?}"
    );
    let wrong = f
        .put_with(
            "k",
            b"abc",
            WriteOptions {
                digest: Some([0; 32]),
                ..WriteOptions::default()
            },
        )
        .await;
    assert!(matches!(wrong, Err(FileError::BadRequest(_))), "{wrong:?}");
    let right: [u8; 32] = Sha256::digest(b"abc").into();
    f.put_with(
        "k2",
        b"abc",
        WriteOptions {
            digest: Some(right),
            ..WriteOptions::default()
        },
    )
    .await
    .expect("matching digest");
    assert!(matches!(f.put("", b"x").await, Err(FileError::BadKey(_))));
    assert!(matches!(
        f.put_with(
            "x",
            b"x",
            WriteOptions {
                content_type: Some("text/plain\r\nx: y".into()),
                ..WriteOptions::default()
            }
        )
        .await,
        Err(FileError::BadRequest(_))
    ));
    assert_eq!(f.get("s", "k").await, None);
    assert_eq!(f.temp_files("s"), 0, "aborted uploads leave no temp file");
    assert_eq!(f.blob_files("s").len(), 1);
}

#[tokio::test]
async fn a_stalled_body_is_dropped() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let store = f.store.with_idle_body(Duration::from_millis(100));
    let (tx, body) = channel_body();
    tx.send(Bytes::from_static(b"ab")).await.expect("send");
    let r = store
        .put("s", "slow", 10, body, WriteOptions::default())
        .await;
    assert!(matches!(r, Err(FileError::Stalled)), "{r:?}");
    drop(tx);
    assert_eq!(f.temp_files("s"), 0);
}

#[tokio::test]
async fn per_object_and_per_slot_caps() {
    let f = Fixture::new(FileLimits {
        bytes: 10,
        objects: 2,
        object_bytes: 8,
        min_free_disk: 0,
    });
    assert!(matches!(
        f.put("big", &[0; 9]).await,
        Err(FileError::TooLarge(8))
    ));
    f.put("a", &[0; 6]).await.expect("a");
    let over = f.put("b", &[0; 5]).await;
    assert!(
        matches!(&over, Err(FileError::Quota(m)) if m == "site file storage limit exceeded (10 bytes)"),
        "{over:?}"
    );
    // Replacing counts the replaced object out.
    f.put("a", &[1; 8]).await.expect("replace a");
    f.put("b", &[0; 2]).await.expect("b");
    let third = f.put("c", &[]).await;
    assert!(
        matches!(&third, Err(FileError::Quota(m)) if m == "site file count limit exceeded (2 objects)"),
        "{third:?}"
    );
    let usage = f.store.usage("s").await.expect("usage");
    assert_eq!((usage.bytes, usage.objects), (10, 2));
}

#[tokio::test]
async fn two_uploads_that_each_fit_alone_but_not_together() {
    let f = Fixture::new(FileLimits {
        bytes: 10,
        ..FileLimits::UNLIMITED
    });
    // The first holds its reservation while its body trickles in.
    let (tx, body) = channel_body();
    let store = f.store.clone();
    let first = tokio::spawn(async move {
        store
            .put("s", "one", 6, body, WriteOptions::default())
            .await
    });
    tx.send(Bytes::from_static(b"abc")).await.expect("send");
    // Wait until the first has been admitted (its temp file exists).
    for _ in 0..200 {
        if f.temp_files("s") == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(f.temp_files("s"), 1);
    let second = f.put("two", &[0; 6]).await;
    assert!(matches!(second, Err(FileError::Quota(_))), "{second:?}");
    tx.send(Bytes::from_static(b"def")).await.expect("send");
    drop(tx);
    first.await.expect("join").expect("first fits");
    // Its reservation is released: a small one fits now.
    f.put("three", &[0; 4]).await.expect("released");
}

#[tokio::test]
async fn preconditions_and_the_public_flag() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let pre = |im: Option<&str>, inm: Option<&str>| WriteOptions {
        preconditions: Preconditions {
            if_match: im.map(str::to_owned),
            if_none_match: inm.map(str::to_owned),
        },
        ..WriteOptions::default()
    };
    let first = f
        .put_with("k", b"1", pre(None, Some("*")))
        .await
        .expect("new");
    assert!(matches!(
        f.put_with("k", b"2", pre(None, Some("*"))).await,
        Err(FileError::Precondition)
    ));
    assert!(matches!(
        f.put_with("k", b"2", pre(Some("\"nope\""), None)).await,
        Err(FileError::Precondition)
    ));
    let etag = format!("\"{}\"", first.sha256);
    f.put_with("k", b"2", pre(Some(&etag), None))
        .await
        .expect("matching");
    assert_eq!(f.get("s", "k").await.as_deref(), Some(&b"2"[..]));
    // The refused blobs went to garbage, not into the store.
    let garbage = f
        .store
        .storage()
        .files_garbage("s", i64::MAX)
        .expect("garbage");
    assert_eq!(garbage.len(), 3, "two refused, one replaced");

    let info = f
        .store
        .update("s", "k", Some(true), Some("image/png".into()))
        .await
        .expect("update");
    assert!(info.public && info.content_type == "image/png");
    assert!(f.put("k", b"3").await.expect("keeps flag").public);
    assert!(matches!(
        f.store.update("s", "nope", Some(true), None).await,
        Err(FileError::NotFound)
    ));
    assert!(f.store.delete("s", "k").await.expect("delete"));
    assert!(!f.store.delete("s", "k").await.expect("again"));
}

#[tokio::test]
async fn a_site_deleted_mid_upload_is_not_recreated() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let (tx, body) = channel_body();
    let store = f.store.clone();
    let upload =
        tokio::spawn(async move { store.put("s", "k", 4, body, WriteOptions::default()).await });
    tx.send(Bytes::from_static(b"ab")).await.expect("send");
    for _ in 0..200 {
        if f.temp_files("s") == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    {
        let _g = sites::lifecycle_lock().write().await;
        sites::remove_site_dir(f.dir.path(), "s").expect("delete site");
    }
    tx.send(Bytes::from_static(b"cd")).await.expect("send");
    drop(tx);
    let r = upload.await.expect("join");
    assert!(matches!(r, Err(FileError::NoSite)), "{r:?}");
    assert!(
        !f.dir.path().join("s").exists(),
        "nothing recreated the site"
    );
    // And a new upload to the gone slot fails without creating it either.
    assert!(matches!(f.put("k", b"x").await, Err(FileError::NoSite)));
    assert!(!f.dir.path().join("s").exists());
}

#[tokio::test]
async fn the_sweep_removes_old_leftovers_and_keeps_fresh_ones() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    f.put("kept", b"kept").await.expect("put");
    f.put("replaced", b"old").await.expect("put");
    f.put("replaced", b"new").await.expect("replace");
    // A crash before the rename (a temp file) and after it (a blob without
    // a row).
    let tmp = f.objects("s").join("tmp/deadbeef.part");
    std::fs::write(&tmp, "partial").expect("tmp");
    let orphan = BlobId::new("orphan.bin").expect("id");
    let shard = f.objects("s").join(orphan.shard());
    std::fs::create_dir_all(&shard).expect("shard");
    std::fs::write(shard.join(orphan.as_str()), "x").expect("orphan");
    assert_eq!(f.blob_files("s").len(), 4);

    // Fresh: nothing goes.
    let hour = Duration::from_secs(3600);
    let swept = sweep_slot(&f.store, "s", hour, hour).await.expect("sweep");
    assert_eq!(swept, sweep::Swept::default());
    assert_eq!(f.blob_files("s").len(), 4);
    assert!(tmp.exists());

    tokio::time::sleep(Duration::from_millis(20)).await;
    let swept = sweep_slot(&f.store, "s", Duration::ZERO, Duration::from_millis(10))
        .await
        .expect("sweep");
    assert_eq!(
        swept,
        sweep::Swept {
            garbage: 1,
            temp: 1,
            orphans: 1
        }
    );
    assert!(!tmp.exists());
    assert_eq!(f.blob_files("s").len(), 2);
    assert_eq!(f.get("s", "kept").await.as_deref(), Some(&b"kept"[..]));
    assert_eq!(f.get("s", "replaced").await.as_deref(), Some(&b"new"[..]));
    assert!(
        f.store
            .storage()
            .files_garbage("s", i64::MAX)
            .expect("garbage")
            .is_empty()
    );
}

#[tokio::test]
async fn a_read_of_an_object_overwritten_while_it_streams_finishes_with_the_old_bytes() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let old = vec![7u8; 200_000];
    f.put("k", &old).await.expect("put");
    let (_, blob) = f.store.row("s", "k").await.expect("row").expect("found");
    let mut reader = f
        .store
        .open("s", &blob, None)
        .await
        .expect("open")
        .expect("blob");
    let mut first = vec![0u8; 1000];
    use tokio::io::AsyncReadExt as _;
    reader.reader.read_exact(&mut first).await.expect("read");
    f.put("k", b"new").await.expect("overwrite");
    // Even with the garbage unlinked at once, the open file reads on.
    sweep_slot(&f.store, "s", Duration::ZERO, Duration::from_secs(3600))
        .await
        .expect("sweep");
    let mut rest = Vec::new();
    reader
        .reader
        .read_to_end(&mut rest)
        .await
        .expect("read rest");
    first.extend(rest);
    assert_eq!(first, old);
    assert_eq!(f.get("s", "k").await.as_deref(), Some(&b"new"[..]));
}

#[tokio::test]
async fn copies_are_links_with_their_own_name() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    f.put("photos/a.jpg", b"jpeg").await.expect("put");
    let copy = f
        .store
        .copy(
            "s",
            "photos/a.jpg",
            "backup/B.JPG",
            None,
            Some(true),
            Preconditions::default(),
        )
        .await
        .expect("copy");
    assert_eq!(copy.sha256, sha(b"jpeg"));
    assert!(copy.public && copy.content_type == "image/jpeg");
    let files = f.blob_files("s");
    assert_eq!(files.len(), 2);
    assert!(files.iter().any(|n| n.ends_with("-b.jpg")), "{files:?}");
    let usage = f.store.usage("s").await.expect("usage");
    assert_eq!((usage.bytes, usage.objects), (8, 2), "a copy counts");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let inodes: std::collections::HashSet<u64> = files
            .iter()
            .map(|n| {
                let id = BlobId::parse(n).expect("id");
                std::fs::metadata(f.objects("s").join(id.shard()).join(n))
                    .expect("stat")
                    .ino()
            })
            .collect();
        assert_eq!(inodes.len(), 1, "one inode, two names");
    }
    assert!(matches!(
        f.store
            .copy("s", "nope", "x", None, None, Preconditions::default())
            .await,
        Err(FileError::NotFound)
    ));
}

#[tokio::test]
async fn a_preview_seeded_from_live_shares_blobs_and_deletes_alone() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    f.put("a", b"alpha").await.expect("put");
    f.put("b", b"beta").await.expect("put");
    f.put("lost", b"gone").await.expect("put");
    f.put("replaced", b"old").await.expect("put");
    f.put("replaced", b"new").await.expect("put"); // live has garbage
    // A store inconsistency: a row whose blob is missing.
    let (_, lost) = f.store.row("s", "lost").await.expect("row").expect("found");
    std::fs::remove_file(f.objects("s").join(lost.shard()).join(lost.as_str())).expect("rm");

    // Built aside (not a slot) and renamed into place, as a reset does.
    let staging = sites::staging_dir(f.dir.path(), "s-preview");
    let data = staging.join("data");
    std::fs::create_dir_all(&data).expect("data");
    let blobs = f
        .store
        .storage()
        .copy_files_to("s", &data.join("files.sqlite"))
        .expect("copy")
        .expect("has files");
    // Seeding needs no lifecycle lock: it completes while one is held.
    {
        let _held = sites::lifecycle_lock().write().await;
        f.store.seed_slot("s", &data, blobs).await.expect("seed");
    }
    std::fs::remove_dir(f.dir.path().join("s/preview")).expect("empty preview");
    std::fs::rename(&staging, f.dir.path().join("s/preview")).expect("swap");

    assert_eq!(
        f.get("preview--s", "a").await.as_deref(),
        Some(&b"alpha"[..])
    );
    // The row naming the missing blob was left out, so nothing in the
    // preview names a blob it doesn't have; live's garbage isn't copied.
    assert_eq!(
        f.store.head("preview--s", "lost").await.expect("head"),
        None
    );
    let usage = f.store.usage("preview--s").await.expect("usage");
    assert_eq!((usage.bytes, usage.objects), (12, 3));
    assert_eq!(f.blob_files("preview--s").len(), 3);
    assert_eq!(
        f.store
            .storage()
            .files_garbage_bytes("preview--s")
            .expect("g"),
        0
    );
    #[cfg(unix)]
    {
        // Hard links across the live and preview data directories.
        use std::os::unix::fs::MetadataExt as _;
        let (_, blob) = f.store.row("s", "a").await.expect("row").expect("found");
        let ino = |slot: &str| {
            std::fs::metadata(f.objects(slot).join(blob.shard()).join(blob.as_str()))
                .expect("stat")
                .ino()
        };
        assert_eq!(ino("s"), ino("preview--s"));
    }
    // Deleting and sweeping in the preview leaves live's bytes alone.
    assert!(f.store.delete("preview--s", "a").await.expect("delete"));
    // Garbage is swept once strictly older than the grace (ms resolution).
    tokio::time::sleep(Duration::from_millis(5)).await;
    sweep_slot(
        &f.store,
        "preview--s",
        Duration::ZERO,
        Duration::from_secs(3600),
    )
    .await
    .expect("sweep");
    assert_eq!(f.get("preview--s", "a").await, None);
    assert_eq!(f.get("s", "a").await.as_deref(), Some(&b"alpha"[..]));
    assert_eq!(f.blob_files("preview--s").len(), 2);
    assert_eq!(f.blob_files("s").len(), 4);
}

#[tokio::test]
async fn garbage_past_the_allowance_is_swept_or_refuses_the_write() {
    // Quota 10 bytes, so the garbage allowance is 10 bytes too.
    let f = Fixture::new(FileLimits {
        bytes: 10,
        ..FileLimits::UNLIMITED
    });
    assert_eq!(f.store.garbage_allowance(), 10);
    f.put("k", &[1; 6]).await.expect("put");
    f.put("k", &[2; 6])
        .await
        .expect("overwrite: 6 bytes of garbage");
    // Another overwrite would make 12 bytes of garbage; nothing has
    // expired (the grace is 15 minutes), so it is refused.
    let r = f.put("k", &[3; 6]).await;
    assert!(
        matches!(&r, Err(FileError::Quota(m)) if m.contains("still being cleaned up")),
        "{r:?}"
    );
    // Deletes are never refused; past the allowance, any write is.
    assert!(f.store.delete("s", "k").await.expect("delete"));
    assert_eq!(f.store.storage().files_garbage_bytes("s").expect("g"), 12);
    assert!(matches!(f.put("j", &[0]).await, Err(FileError::Quota(_))));
    // Once the garbage has expired, the write sweeps it and goes through.
    let st = f.store.storage().clone();
    st.with_files_db_for_tests("s", |c| {
        c.execute("UPDATE garbage SET since = since - 16 * 60 * 1000", [])
    });
    f.put("k", &[4; 6]).await.expect("swept, then written");
    assert_eq!(f.store.storage().files_garbage_bytes("s").expect("g"), 0);
    assert_eq!(f.blob_files("s").len(), 1);
}

#[tokio::test]
async fn an_overwrite_without_a_type_keeps_the_stored_type() {
    let f = Fixture::new(FileLimits::UNLIMITED);
    let typed = WriteOptions {
        content_type: Some("application/x-custom".into()),
        ..WriteOptions::default()
    };
    f.put_with("data.bin", b"1", typed).await.expect("put");
    let again = f.put("data.bin", b"2").await.expect("overwrite");
    assert_eq!(again.content_type, "application/x-custom");
    assert_eq!(
        f.put("new.png", b"3").await.expect("new").content_type,
        "image/png"
    );
}

#[tokio::test]
async fn the_disk_floor_refuses_writes() {
    let f = Fixture::new(FileLimits {
        min_free_disk: u64::MAX / 2,
        ..FileLimits::UNLIMITED
    });
    assert!(matches!(f.put("k", b"x").await, Err(FileError::DiskFull)));
    assert!(free_disk(f.dir.path()).expect("statvfs") > 0);
}
