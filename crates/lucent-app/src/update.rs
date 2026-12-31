//! Settings › About › Updates: one check or download at a time, checked at start and every 3 hours (`watch`) and on
//! demand, every state published as the `update` topic:
//! `checking` → `latest` | `no-release` | `error` | `available` → `downloading` → `verified` | `failed`.
//! Installing is the app's job (`Do::Install`): taskbar back, mutex released, installer started, exit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use lucent_core::diagnostics;
use lucent_core::host::HostRef;
use lucent_core::i18n::{Lang, bi};
use lucent_core::mod_update;
use lucent_core::updater::{self, CheckError, Release};
use parking_lot::Mutex;
use serde_json::{Value, json};

/// The release the last check found: what « Download » fetches.
static FOUND: Mutex<Option<Release>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);
/// « Update now » (Start menu): install as soon as the download is verified.
static INSTALL_WHEN_READY: AtomicBool = AtomicBool::new(false);
static AUTO: AtomicBool = AtomicBool::new(false);

pub fn set_auto(on: bool) {
    AUTO.store(on, Ordering::SeqCst);
}

static NOTICED: AtomicBool = AtomicBool::new(false);

pub fn noticed() {
    NOTICED.store(true, Ordering::SeqCst);
}

pub async fn watch(host: HostRef) {
    tokio::time::sleep(Duration::from_secs(8)).await;
    let _ = tokio::task::spawn_blocking(mod_update::tidy).await;
    for n in 0u32.. {
        if AUTO.load(Ordering::SeqCst) {
            if n % 36 == 0 && FOUND.lock().is_none() {
                check(host.clone()).await;
            }
            let found = FOUND.lock().clone();
            if let Some(rel) = found.filter(|_| !NOTICED.load(Ordering::SeqCst)) {
                host.emit("update:notice", json!({ "release": rel }));
            }
        }
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

const TOAST: &str = "mod-update";

fn said(lang: Lang, kind: &str, title: &str, text: String) -> Value {
    json!({ "id": TOAST, "kind": kind, "title": title, "subtitle": text, "durationMs": 20_000, "secondaryLabel": bi(lang, "Plus tard", "Later"), "secondaryAction": { "kind": "dismiss" } })
}

fn button(mut toast: Value, label: &str) -> Value {
    toast["actionLabel"] = json!(label);
    toast["action"] = json!({ "kind": "window", "label": TOAST });
    toast
}

pub fn notice(lang: Lang, rel: &Value) -> Value {
    let (version, notes) = (rel["version"].as_str().unwrap_or_default(), rel["notes"].as_str().unwrap_or_default());
    let first = notes.lines().find_map(|l| l.strip_prefix("- ")).map(|l| format!(" · {l}")).unwrap_or_default();
    button(said(lang, "system", bi(lang, "Mise à jour du mod disponible", "Mod update available"), format!("{version}{first}")), bi(lang, "Mettre à jour", "Update now"))
}

/// Download the found update and install it once verified.
pub async fn update_now(host: HostRef) {
    if BUSY.load(Ordering::SeqCst) || FOUND.lock().is_none() {
        return;
    }
    noticed();
    INSTALL_WHEN_READY.store(true, Ordering::SeqCst);
    let lang = Lang::parse(&host.settings().language);
    let mut wait = said(lang, "system", bi(lang, "Téléchargement de la mise à jour", "Downloading the update"), bi(lang, "Lucent redémarre tout seul à la fin.", "Lucent restarts by itself when it is done.").into());
    wait["secondaryLabel"] = Value::Null;
    host.emit("toast", wait);
    download(host).await;
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The `update` payload of a check's outcome. Pure.
pub fn checked(r: &Result<Option<Release>, CheckError>) -> Value {
    match r {
        Ok(Some(rel)) => json!({ "state": "available", "release": rel }),
        Ok(None) => json!({ "state": "latest" }),
        Err(CheckError::NoRelease) => json!({ "state": "no-release" }),
        Err(CheckError::Failed(e)) => json!({ "state": "error", "error": e }),
    }
}

pub async fn check(host: HostRef) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    host.emit("update", json!({ "state": "checking" }));
    let r = mod_update::check(VERSION).await;
    if let Ok(Some(rel)) = &r {
        *FOUND.lock() = Some(rel.clone());
    }
    if let Err(CheckError::Failed(e)) = &r {
        diagnostics::note("updater", "error", e);
    }
    BUSY.store(false, Ordering::SeqCst);
    host.emit("update", checked(&r));
}

pub async fn download(host: HostRef) {
    let Some(rel) = FOUND.lock().clone() else { return };
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    let last = Mutex::new(Instant::now() - Duration::from_secs(1));
    let r = mod_update::download(&rel, |got, total| {
        // At most 10 repaints a second, and always the last chunk.
        let mut at = last.lock();
        if at.elapsed() >= Duration::from_millis(100) || Some(got) == total {
            *at = Instant::now();
            host.emit("update", json!({ "state": "downloading", "release": rel, "received": got, "total": total }));
        }
    })
    .await;
    let v = match r {
        Ok(path) if INSTALL_WHEN_READY.swap(false, Ordering::SeqCst) => {
            BUSY.store(false, Ordering::SeqCst);
            host.emit("update", json!({ "state": "verified", "release": rel, "path": path }));
            host.emit("update:install", json!(path));
            return;
        }
        Ok(path) => json!({ "state": "verified", "release": rel, "path": path }),
        Err(e) => {
            if INSTALL_WHEN_READY.swap(false, Ordering::SeqCst) {
                let lang = Lang::parse(&host.settings().language);
                host.emit("toast", button(said(lang, "warning", bi(lang, "La mise à jour a échoué", "The update failed"), e.clone()), bi(lang, "Réessayer", "Try again")));
            }
            diagnostics::note("updater", "error", &e);
            json!({ "state": "failed", "release": rel, "error": e })
        }
    };
    BUSY.store(false, Ordering::SeqCst);
    host.emit("update", v);
}

/// The minisign signature (base64 of the `.sig` file, as Tauri writes it) of `bytes` against `updater::PUBKEY`.
#[allow(dead_code)]
pub fn verify_signature(bytes: &[u8], signature_b64: &str) -> Result<(), String> {
    use base64::Engine;
    let b64 = |s: &str| -> Result<String, String> {
        let raw = base64::engine::general_purpose::STANDARD.decode(s.trim()).map_err(|e| e.to_string())?;
        String::from_utf8(raw).map_err(|e| e.to_string())
    };
    let pk = minisign_verify::PublicKey::decode(&b64(updater::PUBKEY)?).map_err(|e| format!("public key: {e}"))?;
    let sig = minisign_verify::Signature::decode(&b64(signature_b64).map_err(|e| format!("signature: {e}"))?).map_err(|e| format!("signature: {e}"))?;
    pk.verify(bytes, &sig, false).map_err(|e| format!("signature check failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_signature_is_refused() {
        assert!(verify_signature(b"x", "bm90IGEgc2lnbmF0dXJl").unwrap_err().starts_with("signature"));
        assert!(verify_signature(b"x", "%%%").is_err());
    }

    /// A real Tauri release installer and its `.sig`, signed with the same key: the check accepts it and refuses it
    /// with one byte changed. `cargo test -p lucent-app live_signature -- --ignored`.
    #[test]
    #[ignore]
    fn live_signature_of_a_signed_tauri_installer() {
        let exe = std::env::var("LUCENT_SIGNED_EXE").unwrap_or_else(|_| "C:/BuildCache/wingloss/release/bundle/nsis/WinGlass_1.0.1_x64-setup.exe".into());
        let mut bytes = std::fs::read(&exe).expect("signed installer");
        let sig = std::fs::read_to_string(format!("{exe}.sig")).expect(".sig");
        verify_signature(&bytes, &sig).expect("a genuine signature passes");
        let n = bytes.len() / 2;
        bytes[n] ^= 1;
        assert!(verify_signature(&bytes, &sig).is_err(), "a changed byte fails");
    }

    #[test]
    fn the_notice_is_a_toast_with_its_button() {
        let v = notice(Lang::En, &json!({ "version": "3.0.36 mod 3", "notes": "- New things\n- More" }));
        let t: crate::toast::Toast = serde_json::from_value(v).unwrap();
        assert_eq!((t.title.as_str(), t.subtitle.as_deref()), ("Mod update available", Some("3.0.36 mod 3 · New things")));
        assert_eq!(t.action, Some(crate::toast::ToastAction::Window { label: TOAST.into() }));
        assert_eq!(t.secondary_action, Some(crate::toast::ToastAction::Dismiss));
    }

    #[test]
    fn every_check_outcome_has_its_state() {
        let rel = Release { version: "9.9.9".into(), notes: "n".into(), pub_date: String::new(), url: "u".into(), signature: "s".into(), sha256: "0".repeat(64) };
        assert_eq!(checked(&Ok(Some(rel)))["release"]["version"], "9.9.9");
        assert_eq!(checked(&Ok(None))["state"], "latest");
        assert_eq!(checked(&Err(CheckError::NoRelease))["state"], "no-release");
        assert_eq!(checked(&Err(CheckError::Failed("offline".into())))["error"], "offline");
    }
}
