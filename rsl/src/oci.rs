// SPDX-License-Identifier: MIT
//! OCI / Docker Registry v2 image importer (`rsl --import-oci <name> <image-ref>`).
//!
//! Resolves multi-arch `linux/amd64` manifests over HTTPS, verifies every layer's
//! SHA-256 digest, applies OCI whiteout files (`.wh.<name>` and `.wh..wh..opq`),
//! and produces a flattened `.tar.gz` rootfs ready for `ensure_disk_provisioned()`.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};

const DOCKER_HUB_REGISTRY: &str = "registry-1.docker.io";

/// Parsed and validated OCI image reference (`<registry>/<repository>:<reference>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OciImageRef {
    pub registry: String,
    pub repository: String,
    pub reference: String,
}

fn is_safe_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'/' | b':'))
}

impl OciImageRef {
    /// Parse an OCI image reference like `alpine:3.21`, `archlinux`, `ubuntu:24.04`,
    /// `ghcr.io/owner/repo:latest`, or `quay.io/fedora/fedora@sha256:...`.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 512 {
            bail!("invalid OCI image reference '{raw}'");
        }
        if trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'?' | b'#' | b'\\'))
        {
            bail!("invalid characters in OCI image reference '{raw}'");
        }

        // Split optional @digest or :tag (only after the last '/')
        let (name_part, reference) = if let Some((n, digest)) = trimmed.split_once('@') {
            if !is_valid_sha256_digest(digest) {
                bail!("invalid OCI digest '{digest}'");
            }
            (n, digest.to_string())
        } else {
            let last_slash = trimmed.rfind('/');
            let last_colon = trimmed.rfind(':');
            match (last_slash, last_colon) {
                (Some(s), Some(c)) if c > s => (&trimmed[..c], trimmed[c + 1..].to_string()),
                (None, Some(c)) => (&trimmed[..c], trimmed[c + 1..].to_string()),
                _ => (trimmed, "latest".to_string()),
            }
        };

        if !is_safe_segment(&reference) || reference.contains('/') {
            bail!("invalid OCI tag/reference '{reference}'");
        }

        let (registry, repository) = match name_part.split_once('/') {
            Some((first, rest))
                if first.contains('.') || first.contains(':') || first == "localhost" =>
            {
                let reg = if first == "docker.io" || first == "index.docker.io" {
                    DOCKER_HUB_REGISTRY.to_string()
                } else {
                    first.to_string()
                };
                (reg, rest.to_string())
            }
            Some((org, repo)) => (DOCKER_HUB_REGISTRY.to_string(), format!("{org}/{repo}")),
            None => (DOCKER_HUB_REGISTRY.to_string(), format!("library/{name_part}")),
        };

        if !is_safe_segment(&registry)
            || registry.contains('/')
            || !is_safe_segment(&repository)
            || repository.starts_with('/')
            || repository.ends_with('/')
        {
            bail!("invalid OCI registry/repository in '{raw}'");
        }

        Ok(Self {
            registry,
            repository,
            reference,
        })
    }
}

#[must_use]
pub fn is_valid_sha256_digest(digest: &str) -> bool {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parse `WWW-Authenticate: Bearer realm="...",service="...",scope="..."` into key-value pairs.
#[must_use]
pub fn parse_www_authenticate_bearer(header_val: &str) -> Option<HashMap<String, String>> {
    let rest = header_val
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| header_val.trim().strip_prefix("bearer "))?;
    let mut map = HashMap::new();
    let mut cur = rest.trim();
    while !cur.is_empty() {
        let Some(eq) = cur.find('=') else { break };
        let key = cur[..eq].trim().to_ascii_lowercase();
        cur = cur[eq + 1..].trim_start();
        let val = if let Some(after_q) = cur.strip_prefix('"') {
            let Some(end_q) = after_q.find('"') else {
                break;
            };
            let v = &after_q[..end_q];
            cur = after_q[end_q + 1..].trim_start();
            if let Some(after_comma) = cur.strip_prefix(',') {
                cur = after_comma.trim_start();
            }
            v.to_string()
        } else {
            let end = cur.find(',').unwrap_or(cur.len());
            let v = cur[..end].trim().to_string();
            cur = cur[end..].trim_start_matches(',').trim_start();
            v
        };
        if !key.is_empty() {
            map.insert(key, val);
        }
    }
    if map.contains_key("realm") {
        Some(map)
    } else {
        None
    }
}

/// Extract a JSON string value for `"<key>": "<value>"` in a flat or nested snippet.
fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after_colon = rest[colon + 1..].trim_start();
    let after_q = after_colon.strip_prefix('"')?;
    let end_q = after_q.find('"')?;
    Some(after_q[..end_q].to_string())
}

/// Select the `linux`/`amd64` manifest digest from a Docker manifest list or OCI image index.
#[must_use]
pub fn select_amd64_manifest_digest(index_json: &str) -> Option<String> {
    let manifests_pos = index_json.find("\"manifests\"")?;
    let rest = &index_json[manifests_pos..];
    let arr_start = rest.find('[')?;
    let body = &rest[arr_start + 1..];

    // Scan each top-level object `{ ... }` in the `"manifests"` array.
    let mut depth = 0i32;
    let mut obj_start = None;
    for (idx, ch) in body.char_indices() {
        match ch {
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0
                    && let Some(start) = obj_start.take()
                {
                    let obj = &body[start..=idx];
                    let arch = extract_json_str(obj, "architecture");
                    let os = extract_json_str(obj, "os");
                    if arch.as_deref() == Some("amd64")
                        && os.as_deref() == Some("linux")
                        && let Some(digest) = extract_json_str(obj, "digest")
                        && is_valid_sha256_digest(&digest)
                    {
                        return Some(digest);
                    }
                }
            }
            ']' if depth == 0 => break,
            _ => {}
        }
    }
    None
}

/// Extract ordered `sha256:...` layer digests from a Docker v2 / OCI image manifest JSON.
#[must_use]
pub fn parse_manifest_layer_digests(manifest_json: &str) -> Vec<String> {
    let Some(layers_pos) = manifest_json.find("\"layers\"") else {
        return Vec::new();
    };
    let rest = &manifest_json[layers_pos..];
    let Some(arr_start) = rest.find('[') else {
        return Vec::new();
    };
    let body = &rest[arr_start + 1..];
    let mut digests = Vec::new();
    let mut depth = 0i32;
    let mut obj_start = None;
    for (idx, ch) in body.char_indices() {
        match ch {
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth == 0
                    && let Some(start) = obj_start.take()
                {
                    let obj = &body[start..=idx];
                    if let Some(d) = extract_json_str(obj, "digest")
                        && is_valid_sha256_digest(&d)
                    {
                        digests.push(d);
                    }
                }
            }
            ']' if depth == 0 => break,
            _ => {}
        }
    }
    digests
}

/// Apply OCI whiteout markers (`.wh.<name>` and `.wh..wh..opq`) inside `dir` recursively.
pub fn apply_oci_whiteouts(dir: &Path) -> anyhow::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        entries.push(entry?);
    }

    // Check for opaque directory marker first
    let has_opaque = entries
        .iter()
        .any(|e| e.file_name().to_str() == Some(".wh..wh..opq"));
    if has_opaque {
        for e in &entries {
            let p = e.path();
            if e.file_name().to_str() == Some(".wh..wh..opq") {
                let _ = fs::remove_file(&p);
            }
        }
    }

    for entry in entries {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let path = entry.path();
        if name == ".wh..wh..opq" {
            continue;
        }
        if let Some(target_name) = name.strip_prefix(".wh.") {
            if !target_name.is_empty() && !target_name.contains('/') && target_name != ".." {
                let target = dir.join(target_name);
                if let Ok(meta) = fs::symlink_metadata(&target) {
                    if meta.is_dir() {
                        let _ = fs::remove_dir_all(&target);
                    } else {
                        let _ = fs::remove_file(&target);
                    }
                }
            }
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_dir()
        {
            apply_oci_whiteouts(&path)?;
        }
    }
    Ok(())
}

fn is_safe_header_token(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 16_384
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
}

fn is_safe_service_param(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
}

/// Validate a tar entry path from an untrusted OCI layer (rejects absolute paths and `..`).
#[must_use]
pub fn is_safe_oci_tar_entry(entry: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return false;
    }
    for comp in trimmed.split('/') {
        if comp == ".." {
            return false;
        }
    }
    true
}

fn ensure_no_symlink_components(rootfs_dir: &Path, rel_dir: &str) -> anyhow::Result<PathBuf> {
    let mut cur = rootfs_dir.to_path_buf();
    for comp in Path::new(rel_dir).components() {
        match comp {
            std::path::Component::CurDir => continue,
            std::path::Component::Normal(part) => {
                cur.push(part);
                if let Ok(meta) = fs::symlink_metadata(&cur)
                    && meta.file_type().is_symlink()
                {
                    bail!(
                        "refusing OCI operation through symlink '{}'",
                        cur.display()
                    );
                }
            }
            _ => bail!("unsafe relative path component in OCI layer: '{rel_dir}'"),
        }
    }
    Ok(cur)
}

fn inspect_layer_and_apply_opaque_whiteouts(blob_path: &Path, rootfs_dir: &Path) -> anyhow::Result<()> {
    let out = Command::new("tar")
        .args(["-tf", &blob_path.to_string_lossy()])
        .stdin(Stdio::null())
        .output()
        .context("failed to inspect OCI layer tarball")?;
    if !out.status.success() {
        bail!("tar -tf failed on {}", blob_path.display());
    }
    let listing = String::from_utf8_lossy(&out.stdout);
    for raw_line in listing.lines() {
        let entry = raw_line.trim().trim_start_matches("./");
        if entry.is_empty() {
            continue;
        }
        if !is_safe_oci_tar_entry(entry) {
            bail!("unsafe path in OCI layer tarball: '{raw_line}'");
        }
        if let Some(parent) = Path::new(entry).parent()
            && let Some(parent_str) = parent.to_str()
            && !parent_str.is_empty()
        {
            let _ = ensure_no_symlink_components(rootfs_dir, parent_str)?;
        }
        if entry == ".wh..wh..opq" || entry.ends_with("/.wh..wh..opq") {
            let rel_dir = entry
                .strip_suffix("/.wh..wh..opq")
                .unwrap_or("");
            let target_dir = if rel_dir.is_empty() {
                rootfs_dir.to_path_buf()
            } else {
                ensure_no_symlink_components(rootfs_dir, rel_dir)?
            };
            if fs::symlink_metadata(&target_dir).is_ok_and(|m| m.file_type().is_dir()) {
                for existing in fs::read_dir(&target_dir)? {
                    let p = existing?.path();
                    if let Ok(meta) = fs::symlink_metadata(&p) {
                        if meta.is_dir() {
                            let _ = fs::remove_dir_all(&p);
                        } else {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn build_oci_curl_args(extra: &[&str], url: &str, has_token: bool) -> Vec<String> {
    let mut args = vec![
        "--proto".to_string(),
        "=https".to_string(),
        "--proto-redir".to_string(),
        "=https".to_string(),
        "--connect-timeout".to_string(),
        "15".to_string(),
    ];
    for &a in extra {
        args.push(a.to_string());
    }
    if has_token {
        // Read Authorization header from stdin config (`-K -`) so bearer tokens never appear in argv.
        args.push("-K".to_string());
        args.push("-".to_string());
    }
    args.push(url.to_string());
    args
}

fn spawn_curl_with_optional_token(
    args: &[String],
    token: Option<&str>,
) -> anyhow::Result<std::process::Output> {
    let mut cmd = Command::new("curl");
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if token.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().context("failed to spawn curl")?;
    if let Some(tok) = token
        && let Some(mut stdin) = child.stdin.take()
    {
        use std::io::Write;
        writeln!(stdin, "header = \"Authorization: Bearer {tok}\"")?;
    }
    child.wait_with_output().context("failed waiting for curl")
}

fn fetch_registry_token(img: &OciImageRef) -> anyhow::Result<Option<String>> {
    let ping_url = format!("https://{}/v2/", img.registry);
    let ping_args = build_oci_curl_args(
        &["--max-time", "30", "-sS", "-D", "-", "-o", "/dev/null"],
        &ping_url,
        false,
    );
    let out = spawn_curl_with_optional_token(&ping_args, None)
        .context("failed to run curl for OCI registry auth challenge")?;
    let headers = String::from_utf8_lossy(&out.stdout);
    let auth_line = headers
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("www-authenticate:"));
    let Some(line) = auth_line else {
        return Ok(None);
    };
    let val = line.split_once(':').map(|(_, v)| v.trim()).unwrap_or("");
    let Some(params) = parse_www_authenticate_bearer(val) else {
        return Ok(None);
    };
    let realm = params
        .get("realm")
        .context("WWW-Authenticate Bearer missing realm")?;
    if !realm.starts_with("https://")
        || realm
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        bail!("refusing invalid/non-HTTPS OCI auth realm '{realm}'");
    }
    let mut token_url = format!("{realm}?scope=repository:{}:pull", img.repository);
    if let Some(svc) = params.get("service") {
        if !is_safe_service_param(svc) {
            bail!("invalid OCI auth service parameter '{svc}'");
        }
        token_url.push_str("&service=");
        token_url.push_str(svc);
    }
    let tok_args = build_oci_curl_args(&["--max-time", "30", "-fsSL"], &token_url, false);
    let tok_out = spawn_curl_with_optional_token(&tok_args, None)
        .context("failed to fetch OCI registry bearer token")?;
    if !tok_out.status.success() {
        bail!("OCI auth token request failed ({})", tok_out.status);
    }
    let body = String::from_utf8_lossy(&tok_out.stdout);
    let tok = extract_json_str(&body, "token").or_else(|| extract_json_str(&body, "access_token"));
    if let Some(ref t) = tok
        && !is_safe_header_token(t)
    {
        bail!("received malformed OCI bearer token");
    }
    Ok(tok)
}

fn fetch_manifest_json(
    img: &OciImageRef,
    reference: &str,
    token: Option<&str>,
) -> anyhow::Result<String> {
    let url = format!(
        "https://{}/v2/{}/manifests/{}",
        img.registry, img.repository, reference
    );
    let accept = concat!(
        "application/vnd.oci.image.index.v1+json, ",
        "application/vnd.docker.distribution.manifest.list.v2+json, ",
        "application/vnd.oci.image.manifest.v1+json, ",
        "application/vnd.docker.distribution.manifest.v2+json"
    );
    let accept_hdr = format!("Accept: {accept}");
    let args = build_oci_curl_args(&["-fsSL", "-H", &accept_hdr], &url, token.is_some());
    let out = spawn_curl_with_optional_token(&args, token)
        .context("failed to fetch OCI manifest")?;
    if !out.status.success() {
        bail!(
            "failed to fetch OCI manifest for {}:{}: {}",
            img.repository,
            reference,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn verify_file_sha256(path: &Path, expected_digest: &str) -> anyhow::Result<()> {
    let expected_hex = expected_digest
        .strip_prefix("sha256:")
        .context("expected sha256: digest")?;
    let out = Command::new("sha256sum")
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .context("failed to run sha256sum")?;
    if !out.status.success() {
        bail!("sha256sum failed on {}", path.display());
    }
    let actual_hex = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if actual_hex != expected_hex.to_ascii_lowercase() {
        bail!(
            "SHA-256 mismatch for {}: expected {expected_hex}, got {actual_hex}",
            path.display()
        );
    }
    Ok(())
}

/// Pull an OCI image (`linux/amd64`), verify all layer SHA-256 digests, flatten layers,
/// and write a single `.tar.gz` rootfs archive to `out_tar_gz`.
pub fn pull_oci_image_to_rootfs_tarball(
    raw_ref: &str,
    work_dir: &Path,
    out_tar_gz: &Path,
) -> anyhow::Result<OciImageRef> {
    let img = OciImageRef::parse(raw_ref)?;
    let token = fetch_registry_token(&img)?;

    let mut manifest = fetch_manifest_json(&img, &img.reference, token.as_deref())?;
    if let Some(amd64_digest) = select_amd64_manifest_digest(&manifest) {
        manifest = fetch_manifest_json(&img, &amd64_digest, token.as_deref())?;
    }
    let layers = parse_manifest_layer_digests(&manifest);
    if layers.is_empty() {
        bail!("no downloadable linux/amd64 layers found in OCI manifest for '{raw_ref}'");
    }

    let rootfs_dir = work_dir.join("rootfs");
    let blobs_dir = work_dir.join("blobs");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&rootfs_dir)?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&blobs_dir)?;

    for (idx, digest) in layers.iter().enumerate() {
        let blob_path: PathBuf = blobs_dir.join(format!("layer-{idx}.tar"));
        let blob_url = format!(
            "https://{}/v2/{}/blobs/{}",
            img.registry, img.repository, digest
        );
        let blob_path_str = blob_path.to_string_lossy().into_owned();
        let blob_args =
            build_oci_curl_args(&["-fsSL", "-o", &blob_path_str], &blob_url, token.is_some());
        let out = spawn_curl_with_optional_token(&blob_args, token.as_deref())
            .context("failed to download OCI layer blob")?;
        if !out.status.success() {
            bail!("failed to download OCI layer {digest}");
        }
        verify_file_sha256(&blob_path, digest)?;
        inspect_layer_and_apply_opaque_whiteouts(&blob_path, &rootfs_dir)?;

        let status = Command::new("tar")
            .args([
                "-xf",
                &blob_path.to_string_lossy(),
                "-C",
                &rootfs_dir.to_string_lossy(),
                "--no-same-owner",
                "--no-same-permissions",
            ])
            .stdin(Stdio::null())
            .status()
            .context("failed to extract OCI layer tarball")?;
        if !status.success() {
            bail!("tar extraction failed for OCI layer {digest}");
        }
        apply_oci_whiteouts(&rootfs_dir)?;
        let _ = fs::remove_file(&blob_path);
    }

    let status = Command::new("tar")
        .args([
            "-czf",
            &out_tar_gz.to_string_lossy(),
            "-C",
            &rootfs_dir.to_string_lossy(),
            ".",
        ])
        .stdin(Stdio::null())
        .status()
        .context("failed to pack flattened OCI rootfs tarball")?;
    if !status.success() {
        bail!("failed to pack flattened OCI rootfs into {}", out_tar_gz.display());
    }
    Ok(img)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_oci_image_ref_variants_and_rejections() {
        assert_eq!(
            OciImageRef::parse("alpine:3.21").unwrap(),
            OciImageRef {
                registry: "registry-1.docker.io".into(),
                repository: "library/alpine".into(),
                reference: "3.21".into(),
            }
        );
        assert_eq!(
            OciImageRef::parse("archlinux").unwrap(),
            OciImageRef {
                registry: "registry-1.docker.io".into(),
                repository: "library/archlinux".into(),
                reference: "latest".into(),
            }
        );
        assert_eq!(
            OciImageRef::parse("ghcr.io/renkuos/dev-env:v2").unwrap(),
            OciImageRef {
                registry: "ghcr.io".into(),
                repository: "renkuos/dev-env".into(),
                reference: "v2".into(),
            }
        );
        assert!(OciImageRef::parse("../evil:latest").is_err());
        assert!(OciImageRef::parse("alpine:3.21;rm -rf /").is_err());
        assert!(OciImageRef::parse("alpine@sha256:short").is_err());
    }

    #[test]
    fn test_parse_www_authenticate_and_manifest_parsing() {
        let hdr = r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#;
        let map = parse_www_authenticate_bearer(hdr).unwrap();
        assert_eq!(map.get("realm").unwrap(), "https://auth.docker.io/token");
        assert_eq!(map.get("service").unwrap(), "registry.docker.io");

        let index = r#"{
          "manifests": [
            {"digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "platform": {"architecture": "arm64", "os": "linux"}},
            {"digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "platform": {"architecture": "amd64", "os": "linux"}}
          ]
        }"#;
        assert_eq!(
            select_amd64_manifest_digest(index).as_deref(),
            Some("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );

        let manifest = r#"{
          "layers": [
            {"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": "sha256:1111111111111111111111111111111111111111111111111111111111111111"},
            {"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": "sha256:2222222222222222222222222222222222222222222222222222222222222222"}
          ]
        }"#;
        assert_eq!(parse_manifest_layer_digests(manifest).len(), 2);
    }

    #[test]
    fn test_apply_oci_whiteouts_removes_target_and_marker() {
        let dir = tempfile::tempdir().unwrap();
        let etc = dir.path().join("etc");
        fs::create_dir_all(&etc).unwrap();
        fs::write(etc.join("old.conf"), b"old").unwrap();
        fs::write(etc.join(".wh.old.conf"), b"").unwrap();
        fs::write(etc.join("keep.conf"), b"keep").unwrap();

        apply_oci_whiteouts(dir.path()).unwrap();
        assert!(!etc.join("old.conf").exists());
        assert!(!etc.join(".wh.old.conf").exists());
        assert!(etc.join("keep.conf").exists());
        assert!(is_safe_oci_tar_entry("etc/os-release"));
        assert!(!is_safe_oci_tar_entry("/etc/passwd"));
        assert!(!is_safe_oci_tar_entry("etc/../../escape"));
    }

    #[test]
    fn test_opaque_whiteout_rejects_symlink_escape() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        let rootfs = dir.path().join("rootfs");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&rootfs).unwrap();
        let victim = outside.join("victim.txt");
        fs::write(&victim, b"precious").unwrap();
        std::os::unix::fs::symlink(&outside, rootfs.join("escape")).unwrap();

        // Build a malicious layer tarball containing `escape/.wh..wh..opq`.
        let layer_src = dir.path().join("layer_src");
        fs::create_dir_all(layer_src.join("escape")).unwrap();
        fs::write(layer_src.join("escape/.wh..wh..opq"), b"").unwrap();
        let blob = dir.path().join("layer.tar");
        let st = Command::new("tar")
            .args([
                "-cf",
                &blob.to_string_lossy(),
                "-C",
                &layer_src.to_string_lossy(),
                "escape/.wh..wh..opq",
            ])
            .status()
            .unwrap();
        assert!(st.success());

        let err = inspect_layer_and_apply_opaque_whiteouts(&blob, &rootfs).unwrap_err();
        assert!(err.to_string().contains("symlink"));
        assert!(victim.exists(), "host victim file must never be deleted");
    }

    #[test]
    fn test_oci_curl_args_enforce_https_redirect_and_hide_token() {
        let args = build_oci_curl_args(&["-fsSL"], "https://registry.example/v2/", true);
        assert!(args.windows(2).any(|w| w == ["--proto", "=https"]));
        assert!(args.windows(2).any(|w| w == ["--proto-redir", "=https"]));
        assert!(args.windows(2).any(|w| w == ["-K", "-"]));
        assert!(
            !args.iter().any(|a| a.contains("Authorization")),
            "bearer token must never be passed on CLI argv"
        );
    }
}
