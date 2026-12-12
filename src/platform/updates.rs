//! Fixed HTTPS origins. The firmware feed supplies a version only.
//! GitHub release text, browser URLs and arbitrary asset names are never executed.
use audeze_overlay::model::version_parts;
use serde::Deserialize;
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::PathBuf,
    process::{Command, Stdio},
};
use windows::{core::w, Win32::Security::Cryptography::CryptHashCertificate2};

const GITHUB: &str = "https://api.github.com/repos/temdah/AudezeOverlay/releases/latest";
const AUDEZE: &str = "https://audeze-maxwell2.s3.us-east-1.amazonaws.com/maxwell-2-ANC-fw.json";
const SETUP: &str = "Audeze-Overlay-Setup.exe";
type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
struct Firmware {
    version: String,
}
#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    digest: Option<String>,
    size: usize,
}
#[derive(Clone, Debug)]
pub struct Upgrade {
    pub version: String,
    hash: String,
    size: usize,
}

fn parse_release(bytes: &[u8], installed: &str) -> Result<Option<Upgrade>> {
    let invalid = "Invalid GitHub release";
    let release: Release = serde_json::from_slice(bytes).map_err(|_| invalid)?;
    let version = release.tag_name.strip_prefix('v').ok_or(invalid)?;
    let parts = version_parts::<3>(version).ok_or(invalid)?;
    let [a, b, c] = parts;
    if release.draft || release.prerelease || format!("{a}.{b}.{c}") != version {
        return Err(invalid);
    }
    if parts <= version_parts(installed).ok_or(invalid)? {
        return Ok(None);
    }
    let mut installers = release.assets.into_iter().filter(|a| a.name == SETUP);
    let asset = installers.next().ok_or("Installer unavailable")?;
    if installers.next().is_some() || !(1..=32 * 1024 * 1024).contains(&asset.size) {
        return Err(invalid);
    }
    let hash = asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("Missing installer checksum")?;
    Ok(Some(Upgrade {
        version: version.into(),
        hash: hash.to_ascii_lowercase(),
        size: asset.size,
    }))
}

fn get(url: &str, limit: usize) -> Result<Vec<u8>> {
    // Use the Windows inbox client by absolute path. -q ignores user curl config.
    let curl = PathBuf::from(std::env::var_os("SystemRoot").ok_or("Windows unavailable")?)
        .join("System32/curl.exe");
    let mut child = Command::new(curl)
        .creation_flags(0x08000000)
        .args([
            "-q",
            "--fail",
            "--silent",
            "--location",
            "--max-redirs",
            "4",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "6",
            "--max-time",
            if limit > 1048576 { "90" } else { "15" },
            "--max-filesize",
            &limit.to_string(),
            "--user-agent",
            "AudezeOverlay",
            url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
        .map_err(|_| "Windows curl unavailable")?;
    // Bound memory even on older system clients without streaming size checks.
    let mut data = Vec::new();
    let read_ok = child
        .stdout
        .take()
        .is_some_and(|pipe| pipe.take(limit as u64 + 1).read_to_end(&mut data).is_ok());
    if !read_ok || data.len() > limit {
        let _ = child.kill();
    }
    if !child.wait().is_ok_and(|status| status.success()) || !read_ok || data.len() > limit {
        return Err("Check failed. Try again later.");
    }
    Ok(data)
}

pub struct Results {
    pub overlay: Result<Option<Upgrade>>,
    pub firmware: Result<[u16; 4]>,
}
pub fn check() -> Results {
    let overlay =
        get(GITHUB, 512 * 1024).and_then(|data| parse_release(&data, env!("CARGO_PKG_VERSION")));
    let firmware = get(AUDEZE, 64 * 1024).and_then(|data| {
        serde_json::from_slice::<Firmware>(&data)
            .ok()
            .and_then(|f| version_parts(&f.version))
            .ok_or("Invalid Audeze response")
    });
    Results { overlay, firmware }
}

fn digest(data: &[u8]) -> Result<String> {
    let mut hash = [0u8; 32];
    let mut size = 32;
    // SAFETY: data lives through this synchronous call, hash has size writable bytes.
    unsafe {
        CryptHashCertificate2(
            w!("SHA256"),
            0,
            None,
            Some(data),
            Some(hash.as_mut_ptr()),
            &mut size,
        )
    }
    .map_err(|_| "Could not verify installer")?;
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}
impl Upgrade {
    pub fn download(&self) -> Result<Vec<u8>> {
        let url = format!(
            "https://github.com/temdah/AudezeOverlay/releases/download/v{}/{SETUP}",
            self.version
        );
        let data = get(&url, self.size)?;
        if data.len() != self.size || digest(&data)? != self.hash {
            return Err("Installer integrity check failed");
        }
        Ok(data)
    }
    pub fn stage(&self) -> Result<Installer> {
        let data = self.download()?;
        let error = "Could not start setup. Try again.";
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or(error)?)
            .join("AudezeOverlay/Updates");
        self.stage_in(dir, &data)
    }
    fn stage_in(&self, dir: PathBuf, data: &[u8]) -> Result<Installer> {
        let error = "Could not stage setup. Try again.";
        fs::create_dir_all(&dir).map_err(|_| error)?;
        let path = dir.join(format!("Setup-{}-{}.exe", self.version, &self.hash[..16]));
        // Never overwrite an existing executable. Re-check the bytes on disk
        // while denying modification/deletion through process creation.
        if !path.exists() {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .map_err(|_| error)?;
            if f.write_all(data).is_err() {
                drop(f);
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        }
        let mut f = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .map_err(|_| error)?;
        if f.metadata().map_err(|_| error)?.len() != self.size as u64 {
            return Err(error);
        }
        let mut stored = vec![0; self.size];
        f.read_exact(&mut stored).map_err(|_| error)?;
        if digest(&stored)? != self.hash {
            return Err("Cached installer checksum mismatch");
        }
        Ok(Installer {
            path,
            _guard: f,
            hash: self.hash.clone(),
        })
    }
}
pub struct Installer {
    path: PathBuf,
    _guard: fs::File,
    hash: String,
}
impl Installer {
    pub fn matches(&self, release: &Upgrade) -> bool {
        self.hash == release.hash
    }
    pub fn launch(&self) -> Result<()> {
        let error = "Could not launch setup";
        Command::new(&self.path)
            .current_dir(self.path.parent().ok_or(error)?)
            .args(["/SILENT", "/NORESTART", "/UPDATEOVERLAY=yes"])
            .spawn()
            .map_err(|_| error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn staging_rejects_modified_files_and_locks_verified_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "audeze-verify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let release = Upgrade {
            version: "1.2.3".into(),
            hash: digest(b"test").unwrap(),
            size: 4,
        };
        let staged = release.stage_in(dir.clone(), b"test").unwrap();
        assert!(fs::write(&staged.path, b"edit").is_err());
        let path = staged.path.clone();
        drop(staged);
        fs::write(&path, b"edit").unwrap();
        assert!(release.stage_in(dir.clone(), b"test").is_err());
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn only_stable_newer_exact_setup_with_digest() {
        let release=serde_json::json!({"tag_name":"v1.10.0","draft":false,"prerelease":false,"assets":[{"name":SETUP,"digest":format!("sha256:{}","b".repeat(64)),"size":123}]}).to_string();
        assert!(parse_release(release.as_bytes(), "1.9.9")
            .unwrap()
            .is_some());
        assert!(parse_release(release.as_bytes(), "1.10.0")
            .unwrap()
            .is_none());
        for bad in [
            release.replace("false", "true"),
            release.replace("v1.10.0", "v1.10.0/../"),
            release.replace(SETUP, "Other.exe"),
            release.replace("sha256:", "md5:"),
        ] {
            assert!(parse_release(bad.as_bytes(), "1.0.0").is_err());
        }
        assert_eq!(
            digest(b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    #[test]
    #[ignore = "contacts GitHub and Audeze and verifies the live installer without launching it"]
    fn live_feeds() {
        let result = check();
        println!("Firmware {:?}", result.firmware.unwrap());
        result.overlay.unwrap();
        let meta = get(GITHUB, 512 * 1024).unwrap();
        let upgrade = parse_release(&meta, "0.0.0").unwrap().unwrap();
        println!(
            "Overlay {} verified {} bytes",
            upgrade.version,
            upgrade.download().unwrap().len()
        );
    }
}
