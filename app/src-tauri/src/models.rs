//! The built-in model catalogue, the RAM-based tier recommendation, and resumable, verified
//! downloads from Hugging Face.
//!
//! A download streams into `<name>.part`, resumes with an HTTP `Range` request, and is renamed
//! into place only after its SHA-256 matches. A file in place is therefore always complete.

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use reqwest::StatusCode;
use reqwest::header::RANGE;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const GIB: u64 = 1 << 30;
/// A stalled connection fails after this long, so the download can be resumed.
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Tier {
    Standard,
    Light,
}

pub struct ModelFile {
    pub name: &'static str,
    pub url: &'static str,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: &'static str,
}

pub struct TierInfo {
    pub tier: Tier,
    /// The model's display name.
    pub model: &'static str,
    /// The GGUF model, then its vision encoder (mmproj).
    pub files: [ModelFile; 2],
    pub min_ram_gb: u64,
    /// Pages are rendered at this long edge for this model.
    pub render_px: u32,
    /// Measured seconds per page on a 16 GB Apple Silicon Mac, for the setup wizard's estimate.
    pub secs_per_page: u32,
}

/// Values from `docs/specs/2026-12-20-model-evaluation-results.md`. URLs are pinned
/// to a commit, so an upstream re-upload can't break the checksums.
pub static CATALOGUE: [TierInfo; 2] = [
    TierInfo {
        tier: Tier::Standard,
        model: "Qwen3-VL 8B Instruct",
        files: [
            ModelFile {
                name: "Qwen3VL-8B-Instruct-Q4_K_M.gguf",
                url: "https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct-GGUF/resolve/f982a07559d4a2f6c8744d840bf6fccab30eea96/Qwen3VL-8B-Instruct-Q4_K_M.gguf",
                size: 5_027_784_800,
                sha256: "67d1659bfe71b89d50b45a4ad1a9e5b997e5bb16ce5da66a6a6167abd569e9e2",
            },
            ModelFile {
                name: "mmproj-Qwen3VL-8B-Instruct-Q8_0.gguf",
                url: "https://huggingface.co/Qwen/Qwen3-VL-8B-Instruct-GGUF/resolve/f982a07559d4a2f6c8744d840bf6fccab30eea96/mmproj-Qwen3VL-8B-Instruct-Q8_0.gguf",
                size: 752_289_728,
                sha256: "c6ba85508d82f42590e6eb77d5340369ab6fecf107a7561d809523d8aa5f3bfd",
            },
        ],
        min_ram_gb: 16,
        render_px: 2048,
        secs_per_page: 31,
    },
    TierInfo {
        tier: Tier::Light,
        model: "GLM-OCR",
        files: [
            ModelFile {
                name: "GLM-OCR-Q8_0.gguf",
                url: "https://huggingface.co/ggml-org/GLM-OCR-GGUF/resolve/65a42de1148dbed2297e922b5dbc7d9b70c36578/GLM-OCR-Q8_0.gguf",
                size: 950_433_408,
                sha256: "45bc244a6446aff850521dc41f18bc8d7105ad5f0c2c8c28af04e7cc4f4d50b1",
            },
            ModelFile {
                name: "mmproj-GLM-OCR-Q8_0.gguf",
                url: "https://huggingface.co/ggml-org/GLM-OCR-GGUF/resolve/65a42de1148dbed2297e922b5dbc7d9b70c36578/mmproj-GLM-OCR-Q8_0.gguf",
                size: 484_403_648,
                sha256: "9c4b58e33e316ed142eb5dcb41abec3844d3e6e5dc361ffb782c3fa9d175141f",
            },
        ],
        min_ram_gb: 8,
        render_px: 1536,
        secs_per_page: 9,
    },
];

impl Tier {
    pub fn info(self) -> &'static TierInfo {
        match self {
            Tier::Standard => &CATALOGUE[0],
            Tier::Light => &CATALOGUE[1],
        }
    }
}

impl ModelFile {
    pub fn path(&self, dir: &Path) -> PathBuf {
        dir.join(self.name)
    }

    fn part_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.part", self.name))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
pub struct Recommendation {
    pub tier: Tier,
    /// The machine has less RAM than even Light asks for.
    pub may_be_slow: bool,
}

/// Recommends Standard from 16 GB of RAM and Light below that, flagging machines under 8 GB.
///
/// A machine counts as having N GB when it reports more than N - 1 GiB, because the OS
/// reports total RAM minus memory reserved by hardware (a "16 GB" PC can show 15.8 GiB).
pub fn recommend(total_ram: u64) -> Recommendation {
    let has = |gb: u64| total_ram > (gb - 1) * GIB;
    let tier = if has(Tier::Standard.info().min_ram_gb) {
        Tier::Standard
    } else {
        Tier::Light
    };
    Recommendation {
        tier,
        may_be_slow: !has(Tier::Light.info().min_ram_gb),
    }
}

/// This machine's total RAM in bytes, or `None` if it can't be found out.
pub fn total_ram() -> Option<u64> {
    let mut sys = sysinfo::System::new().ok()?;
    sys.refresh_memory();
    Some(sys.total_memory())
}

/// Whether both of the tier's files are downloaded and checked.
pub fn is_installed(tier: Tier, dir: &Path) -> bool {
    tier.info().files.iter().all(|f| in_place(f, dir))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
pub struct Progress {
    /// Bytes on disk so far, across all of the tier's files, including earlier attempts.
    pub done: u64,
    pub total: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("not enough disk space: {needed} bytes needed, {available} available")]
    DiskSpace { needed: u64, available: u64 },
    #[error("download of {name} failed: {source}")]
    Http {
        name: &'static str,
        source: reqwest::Error,
    },
    #[error("download of {name} failed: the server answered {status}")]
    Status {
        name: &'static str,
        status: StatusCode,
    },
    #[error("{name} is corrupt (checksum mismatch) and was deleted")]
    Checksum { name: &'static str },
    #[error("download of {name} stopped early at {got} of {size} bytes")]
    Incomplete {
        name: &'static str,
        got: u64,
        size: u64,
    },
    #[error("file error in {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Downloads the tier's files into `dir`, skipping those already in place and resuming any
/// partial ones. `progress` is called after every received chunk; throttle it before showing it.
pub async fn download(
    tier: Tier,
    dir: &Path,
    progress: impl FnMut(Progress),
) -> Result<(), DownloadError> {
    download_files(&tier.info().files, dir, progress).await
}

async fn download_files(
    files: &[ModelFile],
    dir: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<(), DownloadError> {
    fs::create_dir_all(dir)
        .await
        .map_err(|source| DownloadError::Io {
            path: dir.to_path_buf(),
            source,
        })?;

    let on_disk = |f: &ModelFile| {
        if in_place(f, dir) {
            f.size
        } else {
            file_len(&f.part_path(dir))
        }
    };
    let total: u64 = files.iter().map(|f| f.size).sum();
    let mut done = files.iter().map(on_disk).sum();
    let needed = total.saturating_sub(done);
    // If free space can't be read, try anyway: the write fails if the disk fills up.
    if let Ok(available) = fs4::available_space(dir)
        && available < needed
    {
        return Err(DownloadError::DiskSpace { needed, available });
    }
    progress(Progress { done, total });

    let client = reqwest::Client::builder()
        .connect_timeout(TIMEOUT)
        .read_timeout(TIMEOUT)
        .build()
        // Fails only if the TLS backend can't start; `Client::new` panics on that too.
        .expect("HTTP client");
    for f in files.iter().filter(|f| !in_place(f, dir)) {
        done -= on_disk(f);
        download_file(&client, f, dir, |n| {
            progress(Progress {
                done: done + n,
                total,
            })
        })
        .await?;
        done += f.size;
    }
    Ok(())
}

/// Brings `<name>.part` up to the full size, checks it and renames it into place.
/// `progress` gets the file's bytes on disk.
async fn download_file(
    client: &reqwest::Client,
    f: &ModelFile,
    dir: &Path,
    mut progress: impl FnMut(u64),
) -> Result<(), DownloadError> {
    let part = f.part_path(dir);
    let io = |source| DownloadError::Io {
        path: part.clone(),
        source,
    };

    let mut have = file_len(&part);
    let mut hasher = Sha256::new();
    if have < f.size {
        let mut req = client.get(f.url);
        if have > 0 {
            req = req.header(RANGE, format!("bytes={have}-"));
        }
        let resp = req.send().await.map_err(|source| DownloadError::Http {
            name: f.name,
            source,
        })?;
        let resp = check_status(f, resp)?;
        let mut file = if have > 0 && resp.status() == StatusCode::PARTIAL_CONTENT {
            hash_file(&part, &mut hasher).await.map_err(io)?;
            OpenOptions::new()
                .append(true)
                .open(&part)
                .await
                .map_err(io)?
        } else {
            // A fresh start, or the server ignored the range.
            have = 0;
            File::create(&part).await.map_err(io)?
        };
        let mut body = resp.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(source) => {
                    // Keep what arrived so a retry can resume from it.
                    file.flush().await.map_err(io)?;
                    return Err(DownloadError::Http {
                        name: f.name,
                        source,
                    });
                }
            };
            have += chunk.len() as u64;
            if have > f.size {
                // Too long to be the right file: the checksum branch below deletes it.
                break;
            }
            file.write_all(&chunk).await.map_err(io)?;
            hasher.update(&chunk);
            progress(have);
        }
        file.flush().await.map_err(io)?;
    } else {
        // A full part left by an attempt that stopped before the rename.
        hash_file(&part, &mut hasher).await.map_err(io)?;
    }

    if have < f.size {
        return Err(DownloadError::Incomplete {
            name: f.name,
            got: have,
            size: f.size,
        });
    }
    if have > f.size || hex(&hasher.finalize()) != f.sha256 {
        fs::remove_file(&part).await.map_err(io)?;
        return Err(DownloadError::Checksum { name: f.name });
    }
    fs::rename(&part, f.path(dir)).await.map_err(io)
}

fn check_status(
    f: &ModelFile,
    resp: reqwest::Response,
) -> Result<reqwest::Response, DownloadError> {
    match resp.status() {
        StatusCode::OK | StatusCode::PARTIAL_CONTENT => Ok(resp),
        status => Err(DownloadError::Status {
            name: f.name,
            status,
        }),
    }
}

async fn hash_file(path: &Path, hasher: &mut Sha256) -> std::io::Result<()> {
    let mut file = File::open(path).await?;
    let mut buf = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        hasher.update(&buf[..n]);
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// The file has been downloaded and checked: only a checked file is renamed into place.
fn in_place(f: &ModelFile, dir: &Path) -> bool {
    file_len(&f.path(dir)) == f.size
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &[u8] = b"pretend these are model weights, a few dozen bytes long";

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    fn model_file(server: &MockServer, content: &[u8]) -> ModelFile {
        ModelFile {
            name: "model.gguf",
            url: leak(format!("{}/model.gguf", server.uri())),
            size: content.len() as u64,
            sha256: leak(hex(&Sha256::digest(content))),
        }
    }

    fn mount_full(body: &[u8]) -> Mock {
        Mock::given(method("GET"))
            .and(path("/model.gguf"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body.to_vec()))
    }

    #[test]
    fn recommendation_thresholds() {
        let rec = |gib: f64| recommend((gib * GIB as f64) as u64);
        let standard = Recommendation {
            tier: Tier::Standard,
            may_be_slow: false,
        };
        let light = Recommendation {
            tier: Tier::Light,
            may_be_slow: false,
        };
        let slow = Recommendation {
            tier: Tier::Light,
            may_be_slow: true,
        };
        assert_eq!(rec(64.0), standard);
        assert_eq!(rec(16.0), standard);
        assert_eq!(rec(15.8), standard);
        assert_eq!(rec(15.0), light);
        assert_eq!(rec(8.0), light);
        assert_eq!(rec(7.8), light);
        assert_eq!(rec(7.0), slow);
        assert_eq!(rec(4.0), slow);
    }

    #[test]
    fn catalogue_is_consistent() {
        for info in &CATALOGUE {
            assert_eq!(info.tier.info().tier, info.tier);
            for f in &info.files {
                assert!(f.url.ends_with(&format!("/{}", f.name)));
                assert_eq!(f.sha256.len(), 64);
                assert!(
                    f.sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
            }
        }
    }

    #[test]
    fn installed_only_when_all_files_have_the_right_size() {
        let dir = tempfile::tempdir().unwrap();
        let [model, mmproj] = &Tier::Light.info().files;
        assert!(!is_installed(Tier::Light, dir.path()));
        std::fs::File::create(model.path(dir.path()))
            .unwrap()
            .set_len(model.size)
            .unwrap();
        assert!(!is_installed(Tier::Light, dir.path()));
        let f = std::fs::File::create(mmproj.path(dir.path())).unwrap();
        f.set_len(mmproj.size - 1).unwrap();
        assert!(!is_installed(Tier::Light, dir.path()));
        f.set_len(mmproj.size).unwrap();
        assert!(is_installed(Tier::Light, dir.path()));
    }

    #[tokio::test]
    async fn full_download() {
        let server = MockServer::start().await;
        mount_full(BODY).expect(1).mount(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);
        let mut seen = Vec::new();

        download_files(std::slice::from_ref(&f), dir.path(), |p| seen.push(p))
            .await
            .unwrap();

        assert_eq!(std::fs::read(f.path(dir.path())).unwrap(), BODY);
        assert!(!f.part_path(dir.path()).exists());
        let total = BODY.len() as u64;
        assert_eq!(seen.first(), Some(&Progress { done: 0, total }));
        assert_eq!(seen.last(), Some(&Progress { done: total, total }));
    }

    #[tokio::test]
    async fn resumes_from_a_partial_file() {
        let server = MockServer::start().await;
        let split = 20;
        Mock::given(method("GET"))
            .and(path("/model.gguf"))
            .and(header("range", format!("bytes={split}-").as_str()))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(&BODY[split..]))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);
        std::fs::write(f.part_path(dir.path()), &BODY[..split]).unwrap();
        let mut seen = Vec::new();

        download_files(std::slice::from_ref(&f), dir.path(), |p| seen.push(p))
            .await
            .unwrap();

        assert_eq!(std::fs::read(f.path(dir.path())).unwrap(), BODY);
        assert_eq!(seen[0].done, split as u64);
    }

    #[tokio::test]
    async fn restarts_when_the_server_ignores_the_range() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/model.gguf"))
            .and(header_exists("range"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(BODY))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);
        std::fs::write(f.part_path(dir.path()), &BODY[..20]).unwrap();

        download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap();

        assert_eq!(std::fs::read(f.path(dir.path())).unwrap(), BODY);
    }

    #[tokio::test]
    async fn checksum_mismatch_deletes_the_file() {
        let server = MockServer::start().await;
        mount_full(&vec![b'x'; BODY.len()]).mount(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);

        let err = download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap_err();

        assert!(matches!(err, DownloadError::Checksum { .. }), "{err}");
        assert!(!f.path(dir.path()).exists());
        assert!(!f.part_path(dir.path()).exists());
    }

    #[tokio::test]
    async fn too_long_body_is_rejected_early() {
        let server = MockServer::start().await;
        mount_full(&BODY.repeat(1000)).mount(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);

        let err = download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap_err();

        assert!(matches!(err, DownloadError::Checksum { .. }), "{err}");
        assert!(!f.part_path(dir.path()).exists());
    }

    #[tokio::test]
    async fn server_error_is_reported() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);

        let err = download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap_err();

        assert!(
            matches!(err, DownloadError::Status { status, .. } if status == StatusCode::SERVICE_UNAVAILABLE),
            "{err}"
        );
        assert!(!f.path(dir.path()).exists());
    }

    #[tokio::test]
    async fn short_body_keeps_the_part_for_resuming() {
        let server = MockServer::start().await;
        mount_full(&BODY[..30]).mount(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);

        let err = download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap_err();

        assert!(
            matches!(err, DownloadError::Incomplete { got: 30, .. }),
            "{err}"
        );
        assert_eq!(std::fs::read(f.part_path(dir.path())).unwrap(), &BODY[..30]);
    }

    #[tokio::test]
    async fn skips_files_already_in_place() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let f = model_file(&server, BODY);
        std::fs::write(f.path(dir.path()), BODY).unwrap();

        download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn fails_early_without_disk_space() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let mut f = model_file(&server, BODY);
        f.size = u64::MAX / 2;

        let err = download_files(std::slice::from_ref(&f), dir.path(), |_| {})
            .await
            .unwrap_err();

        assert!(matches!(err, DownloadError::DiskSpace { .. }), "{err}");
    }

    /// Downloads the real Light model (1.4 GB) from Hugging Face. Run by hand:
    /// `MODELS_DIR=<dir> cargo test real_light_download -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn real_light_download() {
        let dir = PathBuf::from(std::env::var("MODELS_DIR").expect("set MODELS_DIR"));
        let mut last = 0;
        download(Tier::Light, &dir, |p| {
            if p.done - last >= 100 << 20 || p.done == p.total {
                println!("{} / {} MB", p.done >> 20, p.total >> 20);
                last = p.done;
            }
        })
        .await
        .unwrap();
        assert!(is_installed(Tier::Light, &dir));
    }
}
