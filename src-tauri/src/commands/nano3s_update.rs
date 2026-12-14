//! Avalon Nano 3S network update: uploads a nano-mujina `MJBUNDL1` firmware
//! bundle to a device already running nano-mujina, over its HTTP API on
//! port 80 (`POST /api/v0/firmware/bundle`). No USB, and Wi-Fi, pool, fan
//! and tuning settings on `/data` are kept.
//!
//! Bundle format and device-side checks are aadhi1014/nano-mujina's
//! `rtos_core/tools/pack_firmware_bundle.py` and `post_firmware_bundle` /
//! `validate_and_stage_firmware` in `mujina-miner/src/api/v0.rs`: magic
//! `MJBUNDL1`, then a little-endian u32 length + bytes for `mujina-minerd`
//! and again for the harness (0 = not included). The device stages every
//! section as `<path>.new`, renames them into place and reboots. It keeps no
//! copy of the old binary, so rollback is uploading a bundle of the previous
//! `mujina-minerd`, or a USB flash (`nano3s.rs`) if the new one won't start.
//!
//! The same checks the device runs are repeated here before anything is
//! sent, and the backend re-inspects the file itself before uploading.

use std::error::Error;
use std::path::Path;
use std::time::Duration;
use reqwest::header::{HeaderValue, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use reqwest::StatusCode;

use sha2::{Digest, Sha256};

const BUNDLE_MAGIC: &[u8] = b"MJBUNDL1";
/// Port nano-mujina serves its API on (`NANO_MUJINA_API_PORT` in the frontend).
const NANO_MUJINA_PORT: u16 = 80;
/// Same bounds the device enforces (`FIRMWARE_MIN_UPLOAD_BYTES` /
/// `FIRMWARE_MAX_UPLOAD_BYTES` in nano-mujina's `api/v0.rs`).
const MIN_SECTION_BYTES: usize = 64 * 1024;
const MAX_SECTION_BYTES: usize = 64 * 1024 * 1024;

/// A bundle whose whole-file SHA-256 matches its published source.
struct KnownBundle {
    sha256: &'static str,
    label: &'static str,
}

const KNOWN_BUNDLES: &[KnownBundle] = &[
    KnownBundle {
        // SHA-256 for nano-mujina v5.3.0 bundle asset (self-healing /mntapp & ipc6.log cap, multi-pool + share deadlock fix, A3197S SDK PLL/PVT, Stage 2 ChipTuner, Dune theme).
        sha256: "fd90e61dcc4798e5695d9d170bfdbf57dea97980ee50e459cdf41478b846dfc0",
        label: "nano-mujina v5.3.0",
    },
    KnownBundle {
        // SHA-256 for nano-mujina v5.1.0 bundle asset (Core 1 freeze recovery, smooth fan ramp, persistent targets, theme-synced LCD, BLE UI).
        sha256: "e2d74a4eee0f79f6ea2cc0a2ea3d386b5a3ab92b62e783e773162440fcb54bd6",
        label: "nano-mujina v5.1.0",
    },
    KnownBundle {
        // SHA-256 for nano-mujina v5.0.8 bundle asset (90C target, -100MHz floor, 140W ceiling in Target/MaxHash, Corona/Plasma screens).
        sha256: "304297efcfebfa70e557d0455951d5594089b46d33dd77649b1fd82ab0a93fdd",
        label: "nano-mujina v5.0.8",
    },
    KnownBundle {
        // SHA-256 for nano-mujina v5.0.5 bundle asset (companion auto-provisioning).
        sha256: "65d39b6d1780b37bfbd6fcaa08ce76958709f80e7f0b4275c30f2a3fdf59f7c6",
        label: "nano-mujina v5.0.5",
    },
    KnownBundle {
        // SHA-256 for nano-mujina v5.0.4 bundle asset (static crt build).
        sha256: "43f81346576c0b55d9710ba83199d6dfc4edc552278472edbd735226cdd687f8",
        label: "nano-mujina v5.0.4",
    },
    KnownBundle {
        // SHA-256 for nano-mujina v5.0.2 bundle asset.
        sha256: "07b608d7886cd43c53c14bfcf3ebaa2690acd0682646f9cf3972bb5587c68525",
        label: "nano-mujina v5.0.2",
    },
    KnownBundle {
        // SHA-256 for the release asset at
        // github.com/IxTechCrypto/mujina/releases/tag/v5.0.1 (and v5.0.0).
        sha256: "5dc0c2c982e38fcb489077767ca4f16bd265213f58ba64d649dc1e650eb32550",
        label: "nano-mujina v5.0.1",
    },
    KnownBundle {
        // SHA-256 GitHub lists for the release asset at
        // github.com/aadhi1014/nano-mujina/releases/tag/alpha-v4.
        // mujina-minerd only, no harness section.
        sha256: "17977de461c726eeb47ae537d371eeae3f9f61d465e169387ac18a48fa5b4fcb",
        label: "nano-mujina alpha-v4",
    },
    KnownBundle {
        // Same source, tag alpha-v3 (mujina-minerd + harness).
        sha256: "5be2f72234c81d16e6f42867258d31592dcacf9f6ebc2124350b9ec37f98405f",
        label: "nano-mujina alpha-v3",
    },
];

#[derive(serde::Serialize, Clone, Debug)]
pub struct BundleInfo {
    pub path: String,
    pub file_size: u64,
    pub sha256: String,
    /// Section lengths in bytes, 0 when the bundle leaves that binary alone.
    pub minerd_bytes: u64,
    pub harness_bytes: u64,
    pub known: Option<String>,
    /// Problems that block the upload outright.
    pub problems: Vec<String>,
    /// Problems the user may proceed past only after acknowledging them.
    pub warnings: Vec<String>,
}

fn read_section<'a>(body: &'a [u8], at: &mut usize, name: &str) -> Result<&'a [u8], String> {
    let len_bytes = body
        .get(*at..*at + 4)
        .ok_or_else(|| format!("bundle ends before the {name} length"))?;
    let len = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;
    *at += 4;
    let section = body
        .get(*at..*at + len)
        .ok_or_else(|| format!("{name} section says {len} bytes but the file is shorter"))?;
    *at += len;
    Ok(section)
}

/// The device's per-binary checks: size bounds, ELF magic, and for
/// mujina-minerd the `nano3s_ipc_` symbols (missing means it was built
/// without the nano3s feature and would run with no board driver).
fn check_section(name: &str, bytes: &[u8], problems: &mut Vec<String>) {
    if bytes.is_empty() {
        return;
    }
    if bytes.len() < MIN_SECTION_BYTES {
        problems.push(format!("{name} is only {} bytes, looks truncated", bytes.len()));
    }
    if bytes.len() > MAX_SECTION_BYTES {
        problems.push(format!("{name} is {} bytes, over the device's limit", bytes.len()));
    }
    if !bytes.starts_with(b"\x7fELF") {
        problems.push(format!("{name} is not an ELF binary"));
    }
    if name == "mujina-minerd" && !bytes.windows(11).any(|w| w == b"nano3s_ipc_") {
        problems.push(
            "mujina-minerd has no nano3s_ipc_* symbols: built without the nano3s feature".into(),
        );
    }
}

pub fn inspect_bundle_bytes(path: &str, body: &[u8]) -> Result<BundleInfo, String> {
    if !body.starts_with(BUNDLE_MAGIC) {
        return Err(
            "not a nano-mujina firmware bundle (no MJBUNDL1 header). A .kdimg goes through \
             the USB flash instead."
                .into(),
        );
    }
    let mut at = BUNDLE_MAGIC.len();
    let minerd = read_section(body, &mut at, "mujina-minerd")?;
    let harness = read_section(body, &mut at, "harness")?;

    let mut problems = Vec::new();
    let mut warnings = Vec::new();
    if minerd.is_empty() && harness.is_empty() {
        problems.push("bundle contains neither mujina-minerd nor the harness".into());
    }
    if at != body.len() {
        problems.push(format!("{} unexpected bytes after the last section", body.len() - at));
    }
    check_section("mujina-minerd", minerd, &mut problems);
    check_section("harness", harness, &mut problems);

    let sha256: String = Sha256::digest(body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let known = KNOWN_BUNDLES
        .iter()
        .find(|k| k.sha256 == sha256)
        .map(|k| k.label.to_string());
    if known.is_none() {
        warnings.push(UNVERIFIED_BUNDLE_WARNING.into());
    }

    Ok(BundleInfo {
        path: path.to_string(),
        file_size: body.len() as u64,
        sha256,
        minerd_bytes: minerd.len() as u64,
        harness_bytes: harness.len() as u64,
        known,
        problems,
        warnings,
    })
}

fn inspect_bundle_file(path: &str) -> Result<(BundleInfo, Vec<u8>), String> {
    let body = std::fs::read(Path::new(path)).map_err(|e| format!("can't read {path}: {e}"))?;
    let info = inspect_bundle_bytes(path, &body)?;
    Ok((info, body))
}

const UNVERIFIED_BUNDLE_WARNING: &str =
    "this bundle's SHA-256 isn't in Torii's list of verified bundles; compare it with \
     the hash published by its source before uploading";

async fn resolve_remote_known_bundle(mut info: BundleInfo) -> BundleInfo {
    if info.known.is_none() {
        if let Some(remote) =
            crate::commands::github_releases::lookup_github_release_sha256(&info.sha256).await
        {
            info.known = Some(remote.label);
            info.warnings.retain(|w| w != UNVERIFIED_BUNDLE_WARNING);
        }
    }
    info
}

#[tauri::command]
pub async fn inspect_nano3s_bundle(path: String) -> Result<BundleInfo, String> {
    let info =
        tauri::async_runtime::spawn_blocking(move || inspect_bundle_file(&path).map(|(info, _)| info))
            .await
            .map_err(|e| format!("bundle check task failed: {e}"))??;
    Ok(resolve_remote_known_bundle(info).await)
}

/// Confirms `ip` is running nano-mujina on a Nano 3S before anything is
/// uploaded: stock Canaan firmware has no API on port 80, and other Mujina
/// boards report a different model.
async fn check_device(client: &reqwest::Client, ip: &str) -> Result<(), String> {
    let url = format!("http://{ip}:{NANO_MUJINA_PORT}/api/v0/miner");
    let state: serde_json::Value = client
        .get(&url)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| format!("{ip} isn't answering as nano-mujina ({url}): {e}"))?
        .json()
        .await
        .map_err(|e| format!("{url} didn't return Mujina's JSON: {e}"))?;
    let is_nano3s = state["boards"]
        .as_array()
        .is_some_and(|b| b.iter().any(|b| b["model"].as_str().is_some_and(|m| m.contains("Nano3s"))));
    if !is_nano3s {
        return Err(format!("{ip} runs Mujina but reports no Avalon Nano3s board"));
    }
    Ok(())
}

/// Returns the Authorization header value if a non-empty token is provided.
pub(crate) fn auth_header(token: Option<&str>) -> Option<String> {
    match token.map(str::trim) {
        Some(t) if !t.is_empty() => Some(format!("Bearer {t}")),
        _ => None,
    }
}

/// Maps response status to an error string, or None if successful.
pub(crate) fn upload_error(status: StatusCode, body: &str) -> Option<String> {
    if status == StatusCode::UNAUTHORIZED {
        Some("the device requires an API token (HTTP 401): enter it in the API token field and try again".to_string())
    } else if !status.is_success() {
        Some(format!("device rejected the bundle (HTTP {status}): {body}"))
    } else {
        None
    }
}

/// Formats an error together with its full `source()` chain so transport
/// failures (TCP resets, broken pipes, timeouts) surface their root cause.
pub(crate) fn format_error_chain(err: &dyn Error) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(src) = current {
        out.push_str(": ");
        out.push_str(&src.to_string());
        current = src.source();
    }
    out
}

/// Uploads the bundle at `path` to the nano-mujina device at `ip`. The device
/// reboots on success; the returned string is its own `detail` message.
#[tauri::command]
pub async fn update_nano3s_bundle(
    ip: String,
    path: String,
    accept_warnings: bool,
    token: Option<String>,
) -> Result<String, String> {
    let path_for_check = path.clone();
    let (info, checked_size, checked_mtime) = tauri::async_runtime::spawn_blocking(move || {
        let meta = std::fs::metadata(Path::new(&path_for_check))
            .map_err(|e| format!("can't stat {path_for_check}: {e}"))?;
        let mtime = meta.modified().ok();
        let (info, _) = inspect_bundle_file(&path_for_check)?;
        Ok::<_, String>((info, meta.len(), mtime))
    })
    .await
    .map_err(|e| format!("bundle check task failed: {e}"))??;
    let info = resolve_remote_known_bundle(info).await;
    if !info.problems.is_empty() {
        return Err(format!("can't upload this bundle: {}", info.problems.join("; ")));
    }
    if !info.warnings.is_empty() && !accept_warnings {
        return Err(format!("not acknowledged: {}", info.warnings.join("; ")));
    }

    let check_client = reqwest::Client::new();
    check_device(&check_client, &ip).await?;

    // Dedicated HTTP/1.1 client with no idle connection pooling so the upload
    // never reuses `check_device()`'s keep-alive socket.
    let upload_client = reqwest::Client::builder()
        .http1_only()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|e| format!("upload http client init failed: {}", format_error_chain(&e)))?;

    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| format!("can't open {path} for upload: {e}"))?;
    let meta = file
        .metadata()
        .await
        .map_err(|e| format!("can't stat {path} for upload: {e}"))?;
    let file_size = meta.len();
    let current_mtime = meta.modified().ok();
    if file_size != checked_size || current_mtime != checked_mtime {
        return Err(format!(
            "{path} changed on disk after verification; re-select the bundle and try again"
        ));
    }

    let url = format!("http://{ip}:{NANO_MUJINA_PORT}/api/v0/firmware/bundle");
    let mut req = upload_client
        .post(&url)
        .header(CONTENT_TYPE, "application/octet-stream")
        .header(CONTENT_LENGTH, file_size)
        .body(reqwest::Body::from(file))
        // ~19 MB over the device's Wi-Fi, plus staging to NAND.
        .timeout(Duration::from_secs(180));
    if let Some(auth) = auth_header(token.as_deref()) {
        let mut val = HeaderValue::from_str(&auth).map_err(|_| {
            "the API token contains characters that can't go in an HTTP header".to_string()
        })?;
        val.set_sensitive(true);
        req = req.header(AUTHORIZATION, val);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("upload to {url} failed: {}", format_error_chain(&e)))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if let Some(err) = upload_error(status, &text) {
        return Err(err);
    }
    let detail = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v["detail"].as_str().map(str::to_string))
        .unwrap_or(text);
    Ok(detail)
}

#[tauri::command]
pub fn nano3s_default_bundle() -> Option<String> {
    crate::external::default_nano3s_bundle()
}

#[tauri::command]
pub async fn fetch_latest_nano3s_bundle(url: Option<String>) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .user_agent("torii-provisioner")
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("http client init failed: {e}"))?;

    let (download_url, filename) = match url.filter(|u| !u.trim().is_empty()) {
        Some(u) => {
            let fname = u.split('/').last().unwrap_or("nano-mujina-bundle.bin").to_string();
            (u, fname)
        }
        None => {
            let latest = crate::commands::github_releases::get_latest_nano3s_release()
                .await
                .unwrap_or_else(|_| crate::commands::github_releases::fallback_nano3s_release());
            let u = latest.bundle_url.unwrap_or_else(|| {
                "https://github.com/IxTechCrypto/mujina/releases/download/v5.3.0/nano-mujina-v5.3.0-bundle.bin".to_string()
            });
            (u, latest.bundle_filename)
        }
    };

    let resp = client
        .get(&download_url)
        .send()
        .await
        .map_err(|e| format!("failed to download bundle from {download_url}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("download from {download_url} returned HTTP {}", resp.status()));
    }

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("failed to read bundle stream: {e}"))?;

    let downloads_dir = std::env::var("USERPROFILE")
        .map(|u| std::path::PathBuf::from(u).join("Downloads"))
        .unwrap_or_else(|_| std::path::PathBuf::from("."));

    let target_path = downloads_dir.join(filename);
    std::fs::write(&target_path, &bytes)
        .map_err(|e| format!("failed to save bundle to {}: {e}", target_path.display()))?;

    Ok(target_path.to_string_lossy().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_header_rules() {
        assert_eq!(auth_header(None), None);
        assert_eq!(auth_header(Some("")), None);
        assert_eq!(auth_header(Some("   ")), None);
        assert_eq!(auth_header(Some(" abc ")), Some("Bearer abc".to_string()));
        assert_eq!(auth_header(Some("secret123")), Some("Bearer secret123".to_string()));
    }

    #[test]
    fn upload_error_mapping() {
        assert_eq!(upload_error(StatusCode::OK, "ok"), None);
        let err401 = upload_error(StatusCode::UNAUTHORIZED, "API token required").unwrap();
        assert!(err401.contains("HTTP 401"));
        assert!(!err401.contains("API token required"));
        let err500 = upload_error(StatusCode::INTERNAL_SERVER_ERROR, "failed to unpack").unwrap();
        assert!(err500.contains("HTTP 500"));
        assert!(err500.contains("failed to unpack"));
    }

    fn elf(len: usize, nano3s: bool) -> Vec<u8> {
        let mut b = vec![0u8; len];
        b[..4].copy_from_slice(b"\x7fELF");
        if nano3s {
            b[100..111].copy_from_slice(b"nano3s_ipc_");
        }
        b
    }

    fn bundle(minerd: &[u8], harness: &[u8]) -> Vec<u8> {
        let mut b = BUNDLE_MAGIC.to_vec();
        for s in [minerd, harness] {
            b.extend_from_slice(&(s.len() as u32).to_le_bytes());
            b.extend_from_slice(s);
        }
        b
    }

    #[test]
    fn accepts_minerd_only_bundle() {
        let info = inspect_bundle_bytes("b", &bundle(&elf(MIN_SECTION_BYTES, true), &[])).unwrap();
        assert!(info.problems.is_empty(), "{:?}", info.problems);
        assert_eq!(info.minerd_bytes, MIN_SECTION_BYTES as u64);
        assert_eq!(info.harness_bytes, 0);
        // Not a published bundle, so it needs acknowledgement.
        assert_eq!(info.warnings.len(), 1);
    }

    #[test]
    fn rejects_kdimg_and_truncation() {
        assert!(inspect_bundle_bytes("b", &[0x93, 0x8f, 0xcb, 0x27, 0, 0])
            .unwrap_err()
            .contains("MJBUNDL1"));
        let mut b = bundle(&elf(MIN_SECTION_BYTES, true), &[]);
        b.truncate(b.len() - 10);
        assert!(inspect_bundle_bytes("b", &b).is_err());
    }

    #[test]
    fn flags_minerd_without_nano3s_feature() {
        let info = inspect_bundle_bytes("b", &bundle(&elf(MIN_SECTION_BYTES, false), &[])).unwrap();
        assert!(info.problems.iter().any(|p| p.contains("nano3s feature")));
    }

    #[test]
    fn flags_empty_bundle_and_trailing_bytes() {
        let info = inspect_bundle_bytes("b", &bundle(&[], &[])).unwrap();
        assert!(info.problems.iter().any(|p| p.contains("neither")));
        let mut b = bundle(&elf(MIN_SECTION_BYTES, true), &[]);
        b.push(0);
        let info = inspect_bundle_bytes("b", &b).unwrap();
        assert!(info.problems.iter().any(|p| p.contains("unexpected bytes")));
    }

    #[test]
    fn format_error_chain_joins_sources() {
        #[derive(Debug)]
        struct Outer(&'static str, Box<dyn Error>);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.0)
            }
        }
        impl Error for Outer {
            fn source(&self) -> Option<&(dyn Error + 'static)> {
                Some(&*self.1)
            }
        }

        let inner = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset by peer");
        let outer = Outer("error sending request", Box::new(inner));
        assert_eq!(
            format_error_chain(&outer),
            "error sending request: connection reset by peer"
        );
    }

    /// Check a real bundle: `TORII_TEST_BUNDLE=/path/to.bin cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn inspects_real_bundle_from_env() {
        let path = std::env::var("TORII_TEST_BUNDLE").expect("set TORII_TEST_BUNDLE");
        let (info, _) = inspect_bundle_file(&path).unwrap();
        println!("{info:#?}");
        assert!(info.problems.is_empty(), "{:?}", info.problems);
    }
}
