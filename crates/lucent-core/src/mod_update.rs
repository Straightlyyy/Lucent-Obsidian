use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::updater::{self, CheckError, Release};

pub const NUMBER: u32 = 3;
pub const PAGE: &str = "https://github.com/Straightlyyy/Lucent-Obsidian";
const FEED: &str = "https://api.github.com/repos/Straightlyyy/Lucent-Obsidian/releases/latest";
const FILES: &str = "https://github.com/Straightlyyy/Lucent-Obsidian/releases/download/";
const ZIP: &str = "Lucent-mod.zip";
const EXE: &str = "lucent-obsidian-mod.exe";
const DLL: &str = "WebView2Loader.dll";
const MOST: u64 = 200 << 20;

type Version = (u64, u64, u64, u32);

fn tag(t: &str) -> Option<Version> {
    let (base, n) = t.trim().trim_start_matches('v').split_once("-mod.")?;
    let mut it = base.split('.').map(|p| p.parse::<u64>().ok());
    let v = (it.next()??, it.next()??, it.next()??, n.parse().ok()?);
    it.next().is_none().then_some(v)
}

fn mine(base: &str) -> Option<Version> {
    tag(&format!("{base}-mod.{NUMBER}"))
}

pub fn label(base: &str) -> String {
    format!("{base} · mod {NUMBER}")
}

fn notes(body: &str) -> String {
    let points: Vec<&str> = body.lines().map(str::trim).filter(|l| l.starts_with("- ") || l.starts_with("* ")).collect();
    if points.is_empty() { body.trim().to_string() } else { points.join("\n") }
}

fn read(v: &Value, base: &str) -> Result<Option<Release>, String> {
    let text = |x: &Value| x.as_str().unwrap_or_default().trim().to_string();
    let name = text(&v["tag_name"]);
    let Some(there) = tag(&name) else { return Err(format!("unknown release tag {name:?}")) };
    if v["draft"] == true || v["prerelease"] == true || mine(base).is_none_or(|m| there <= m) {
        return Ok(None);
    }
    let Some(file) = v["assets"].as_array().and_then(|a| a.iter().find(|f| f["name"] == ZIP && f["state"] == "uploaded")) else {
        return Ok(None);
    };
    let (url, digest) = (text(&file["browser_download_url"]), text(&file["digest"]));
    let sha256 = digest.strip_prefix("sha256:").unwrap_or_default().to_ascii_lowercase();
    if !url.starts_with(FILES) || sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("the release has no file with a checksum".into());
    }
    let (a, b, c, n) = there;
    Ok(Some(Release { version: format!("{a}.{b}.{c} mod {n}"), notes: notes(&text(&v["body"])), pub_date: text(&v["published_at"]), url, signature: String::new(), sha256 }))
}

pub async fn check(base: &str) -> Result<Option<Release>, CheckError> {
    let fail = |e: reqwest::Error| CheckError::Failed(e.to_string());
    let resp = updater::client().map_err(CheckError::Failed)?.get(FEED).header("Accept", "application/vnd.github+json").send().await.map_err(fail)?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(CheckError::NoRelease);
    }
    let v: Value = resp.error_for_status().map_err(fail)?.json().await.map_err(fail)?;
    read(&v, base).map_err(CheckError::Failed)
}

fn number(b: &[u8], at: usize, len: usize) -> Option<usize> {
    b.get(at..at.checked_add(len)?).map(|s| s.iter().rev().fold(0usize, |n, x| n << 8 | *x as usize))
}

fn unpack(zip: &[u8], wanted: &str) -> Result<Vec<u8>, String> {
    let bad = || "the download is not a complete zip".to_string();
    let end = zip.len().checked_sub(22).ok_or_else(bad)?;
    let tail = (end.saturating_sub(65_535)..=end).rev().find(|&i| zip[i..].starts_with(b"PK\x05\x06")).ok_or_else(bad)?;
    let (count, mut at) = (number(zip, tail + 10, 2).ok_or_else(bad)?, number(zip, tail + 16, 4).ok_or_else(bad)?);
    for _ in 0..count {
        if !zip.get(at..).is_some_and(|z| z.starts_with(b"PK\x01\x02")) {
            return Err(bad());
        }
        let n = |o, l| number(zip, at + o, l).ok_or_else(bad);
        let (how, crc, packed, size, name, extra, comment, local) = (n(10, 2)?, n(16, 4)?, n(20, 4)?, n(24, 4)?, n(28, 2)?, n(30, 2)?, n(32, 2)?, n(42, 4)?);
        let path = String::from_utf8_lossy(zip.get(at + 46..at + 46 + name).ok_or_else(bad)?).replace('\\', "/");
        at += 46 + name + extra + comment;
        if path.rsplit('/').next() != Some(wanted) {
            continue;
        }
        if size as u64 > MOST {
            return Err(format!("{wanted} is too big"));
        }
        let from = local + 30 + number(zip, local + 26, 2).ok_or_else(bad)? + number(zip, local + 28, 2).ok_or_else(bad)?;
        let raw = zip.get(from..from.checked_add(packed).ok_or_else(bad)?).ok_or_else(bad)?;
        let mut out = Vec::with_capacity(size);
        match how {
            0 => out.extend_from_slice(raw),
            8 => {
                flate2::read::DeflateDecoder::new(raw).take(size as u64 + 1).read_to_end(&mut out).map_err(|e| e.to_string())?;
            }
            _ => return Err(format!("{wanted} is packed in an unknown way")),
        }
        let mut sum = flate2::Crc::new();
        sum.update(&out);
        if out.len() != size || sum.sum() as usize != crc {
            return Err(format!("{wanted} arrived damaged"));
        }
        return Ok(out);
    }
    Err(format!("{wanted} is not in the download"))
}

fn folder() -> PathBuf {
    crate::storage::db::data_dir().join("update")
}

fn installed() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

pub async fn download(r: &Release, progress: impl Fn(u64, Option<u64>)) -> Result<PathBuf, String> {
    let zip = updater::fetch(&r.url, MOST, progress).await?;
    updater::verify(&zip, r)?;
    let (exe, dll) = (unpack(&zip, EXE)?, unpack(&zip, DLL)?);
    if !exe.starts_with(b"MZ") || !dll.starts_with(b"MZ") {
        return Err("the download holds no program".into());
    }
    let home = installed()?;
    let probe = home.with_file_name("lucent-update.tmp");
    std::fs::write(&probe, b"").map_err(|e| format!("{}: {e}", home.parent().unwrap_or(&home).display()))?;
    let _ = std::fs::remove_file(&probe);
    let dir = folder();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    std::fs::write(dir.join(DLL), dll).map_err(|e| e.to_string())?;
    let path = dir.join(EXE);
    std::fs::write(&path, exe).map_err(|e| e.to_string())?;
    Ok(path)
}

fn put(new: &Path, at: &Path) -> Result<PathBuf, String> {
    let old = at.with_extension("old");
    let _ = std::fs::remove_file(&old);
    if at.exists() {
        std::fs::rename(at, &old).map_err(|e| format!("{}: {e}", at.display()))?;
    }
    if let Err(e) = std::fs::copy(new, at) {
        back(&old, at);
        return Err(format!("{}: {e}", at.display()));
    }
    Ok(old)
}

fn back(old: &Path, at: &Path) {
    if old.exists() {
        let _ = std::fs::remove_file(at);
        let _ = std::fs::rename(old, at);
    }
}

pub fn install(new: &Path) -> Result<(), String> {
    swap(new, &installed()?)
}

fn swap(new: &Path, at: &Path) -> Result<(), String> {
    let (new_dll, dll) = (new.with_file_name(DLL), at.with_file_name(DLL));
    let same = std::fs::read(&new_dll).ok() == std::fs::read(&dll).ok();
    let old_dll = if same { None } else { Some(put(&new_dll, &dll)?) };
    let undo_dll = || if let Some(old) = &old_dll { back(old, &dll) };
    let old = put(new, at).inspect_err(|_| undo_dll())?;
    std::process::Command::new(at).current_dir(at.parent().unwrap_or(at)).spawn().map(|_| ()).map_err(|e| {
        back(&old, at);
        undo_dll();
        e.to_string()
    })
}

pub fn tidy() {
    if let Ok(at) = installed() {
        for f in [at.clone(), at.with_file_name(DLL)] {
            let _ = std::fs::remove_file(f.with_extension("old"));
        }
    }
    let _ = std::fs::remove_dir_all(folder());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str) -> Value {
        json!({ "tag_name": tag, "draft": false, "prerelease": false, "body": "Hello\n\nNew:\n- one\n- two\n\nInstall: x", "published_at": "2026-12-31T00:00:00Z",
            "assets": [{ "name": ZIP, "state": "uploaded", "digest": format!("sha256:{}", "a".repeat(64)), "browser_download_url": format!("{FILES}{tag}/{ZIP}") }] })
    }

    #[test]
    fn only_a_newer_mod_is_offered() {
        let next = format!("v3.0.36-mod.{}", NUMBER + 1);
        let r = read(&release(&next), "3.0.36").unwrap().unwrap();
        assert_eq!((r.version, r.notes.as_str()), (format!("3.0.36 mod {}", NUMBER + 1), "- one\n- two"));
        assert!(read(&release(&format!("v3.0.36-mod.{NUMBER}")), "3.0.36").unwrap().is_none());
        assert!(read(&release("v3.0.36-mod.1"), "3.0.36").unwrap().is_none());
        assert!(read(&release("v3.0.36-mod.10"), "3.0.36").unwrap().is_some());
        assert!(read(&release("v3.0.40-mod.1"), "3.0.36").unwrap().is_some());
        assert!(read(&release("v3.0.35-mod.99"), "3.0.36").unwrap().is_none());
        assert!(read(&release("v9.9.9"), "3.0.36").is_err());
    }

    #[test]
    fn a_release_without_its_file_waits_and_a_strange_one_is_refused() {
        let mut v = release("v3.0.36-mod.99");
        v["assets"][0]["state"] = json!("starter");
        assert!(read(&v, "3.0.36").unwrap().is_none());
        v["assets"] = json!([]);
        assert!(read(&v, "3.0.36").unwrap().is_none());
        let mut v = release("v3.0.36-mod.99");
        v["assets"][0]["browser_download_url"] = json!("https://example.com/Lucent-mod.zip");
        assert!(read(&v, "3.0.36").is_err());
        let mut v = release("v3.0.36-mod.99");
        v["assets"][0]["digest"] = Value::Null;
        assert!(read(&v, "3.0.36").is_err());
    }

    #[test]
    fn the_real_zip_opens_and_a_damaged_one_does_not() {
        let Ok(path) = std::env::var("LUCENT_MOD_ZIP") else { return };
        let zip = std::fs::read(path).unwrap();
        let exe = unpack(&zip, EXE).unwrap();
        assert!(exe.starts_with(b"MZ") && exe.len() > 20_000_000);
        assert!(unpack(&zip, DLL).unwrap().starts_with(b"MZ"));
        assert!(unpack(&zip, "nothing.exe").is_err());
        assert!(unpack(&zip[..zip.len() / 2], EXE).is_err());
        let mut hurt = zip.clone();
        let n = hurt.len() / 2;
        hurt[n] ^= 0xFF;
        assert!(unpack(&hurt, EXE).is_err());
        assert!(unpack(b"", EXE).is_err());
    }

    #[test]
    fn a_failed_swap_leaves_the_old_program() {
        let dir = std::env::temp_dir().join(format!("lucent-swap-{}", std::process::id()));
        let new = dir.join("new");
        std::fs::create_dir_all(&new).unwrap();
        let at = dir.join("lucent-obsidian.exe");
        std::fs::write(&at, "old").unwrap();
        std::fs::write(dir.join(DLL), "old dll").unwrap();
        std::fs::write(new.join(EXE), "not a program").unwrap();
        std::fs::write(new.join(DLL), "new dll").unwrap();
        assert!(swap(&new.join(EXE), &at).is_err());
        assert_eq!(std::fs::read(&at).unwrap(), b"old");
        assert_eq!(std::fs::read(dir.join(DLL)).unwrap(), b"old dll");
        assert!(swap(&new.join("missing.exe"), &at).is_err());
        assert_eq!(std::fs::read(&at).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(dir);
    }
}
