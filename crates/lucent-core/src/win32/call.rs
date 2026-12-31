use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Serialize;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{DEVICE_STATE_ACTIVE, EDataFlow, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, eCapture, eRender};
use windows::Win32::System::Com::{CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationInvokePattern, TreeScope_Descendants, UIA_BoundingRectanglePropertyId, UIA_ButtonControlTypeId,
    UIA_ControlTypePropertyId, UIA_InvokePatternId, UIA_NamePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::EnumWindows;
use windows::core::{BOOL, Interface};

use super::apps_enum::{friendly_name, process_image_path, window_pid, window_title};
use super::audio::{RawSession, device_sessions, scalar_to_percent};
use super::screen_time::BROWSERS;

const GRACE: i64 = 2_500;
const HUNG: i64 = 4_000;
const IDLE: Duration = Duration::from_millis(1_800);
const WEBVIEW: &str = "msedgewebview2";

const APPS: &[&str] = &[
    "vesktop", "vencorddesktop", "equibop", "legcord", "armcord", "webcord", "goofcord", "dorion", "ferrocord", "abaddon", "ripcord", "ms-teams", "teams", "msteams", "zoom", "slack", "whatsapp",
    "whatsapp.root", "telegram", "ayugram", "64gram", "kotatogram", "unigram", "signal", "skype", "webex", "ciscocollabhost", "webexmta", "element", "element-nightly", "guilded", "teamspeak",
    "ts3client_win64", "ts3client_win32", "mumble", "viber", "messenger", "wechat", "weixin", "wechatappex", "line", "kakaotalk", "ringcentral", "jitsi", "jitsi meet", "phoneexperiencehost",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Call {
    pub app: String,
    pub sound: String,
    pub name: String,
    pub pid: u32,
    pub since: i64,
    pub deaf: bool,
    pub volume: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallState {
    pub calls: Vec<Call>,
    pub muted: bool,
}

fn stem(path: &str) -> String {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path).to_ascii_lowercase();
    file.strip_suffix(".exe").map(str::to_string).unwrap_or(file)
}

fn is_browser(stem: &str) -> bool {
    BROWSERS.contains(&stem)
}

fn is_discord(stem: &str) -> bool {
    stem.starts_with("discord") || ["vesktop", "vencorddesktop", "equibop", "legcord", "armcord", "webcord", "goofcord", "dorion", "ferrocord"].contains(&stem)
}

fn makes_calls(stem: &str) -> bool {
    is_discord(stem) || is_browser(stem) || APPS.contains(&stem)
}

struct Track {
    since: i64,
    seen: i64,
    hung: Option<i64>,
}

#[derive(Default)]
struct Tracks(HashMap<String, Track>);

struct Sign<'a> {
    app: &'a str,
    talks: bool,
    plays: bool,
}

impl Tracks {
    fn step(&mut self, now: i64, signs: &[Sign]) -> Vec<(String, i64)> {
        for s in signs {
            let key = s.app.to_ascii_lowercase();
            if s.talks {
                self.0.entry(key.clone()).or_insert(Track { since: now, seen: now, hung: None });
            }
            if let Some(t) = self.0.get_mut(&key) {
                if s.talks || (s.plays && t.hung.is_none() && !is_browser(&stem(s.app))) {
                    t.seen = now;
                }
            }
        }
        let talking = |key: &str| signs.iter().any(|s| s.talks && s.app.eq_ignore_ascii_case(key));
        self.0.retain(|key, t| {
            if let Some(at) = t.hung {
                if !talking(key) {
                    return false;
                }
                if now - at >= HUNG {
                    t.hung = None;
                }
            }
            now - t.seen <= GRACE
        });
        let mut out: Vec<(String, i64)> = self.0.iter().filter(|(_, t)| t.hung.is_none()).map(|(k, t)| (k.clone(), t.since)).collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }

    fn hang(&mut self, app: &str, now: i64) {
        if let Some(t) = self.0.get_mut(&app.to_ascii_lowercase()) {
            t.hung = Some(now);
        }
    }
}

static TRACKS: Lazy<Mutex<Tracks>> = Lazy::new(Default::default);
static LAST: Mutex<Option<(Instant, Vec<Call>)>> = Mutex::new(None);

fn now_ms() -> i64 {
    chrono::Local::now().timestamp_millis()
}

fn enumerator() -> Option<IMMDeviceEnumerator> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()
    }
}

fn devices(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Vec<IMMDevice> {
    unsafe {
        let Ok(all) = enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { return Vec::new() };
        (0..all.GetCount().unwrap_or(0)).filter_map(|i| all.Item(i).ok()).collect()
    }
}

fn parents() -> HashMap<u32, u32> {
    let mut out = HashMap::new();
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut entry).is_ok();
            while ok {
                out.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                ok = Process32NextW(snap, &mut entry).is_ok();
            }
            let _ = CloseHandle(snap);
        }
    }
    out
}

fn host(pid: u32, exe: &str, parents: &mut Option<HashMap<u32, u32>>, path_of: impl Fn(u32) -> Option<String>) -> String {
    if stem(exe) != WEBVIEW {
        return exe.to_string();
    }
    let map = parents.get_or_insert_with(self::parents);
    let mut at = pid;
    for _ in 0..6 {
        let Some(&up) = map.get(&at) else { break };
        let Some(path) = path_of(up) else { break };
        if stem(&path) != WEBVIEW {
            return path;
        }
        at = up;
    }
    exe.to_string()
}

struct Side {
    app: String,
    raw: RawSession,
}

fn sides(enumerator: &IMMDeviceEnumerator, flow: EDataFlow, parents: &mut Option<HashMap<u32, u32>>) -> Vec<Side> {
    let mut out = Vec::new();
    for device in devices(enumerator, flow) {
        for (raw, _) in device_sessions(&device).unwrap_or_default() {
            if raw.is_system || raw.expired || raw.exe.is_empty() {
                continue;
            }
            let app = host(raw.pid, &raw.exe, parents, process_image_path);
            if makes_calls(&stem(&app)) {
                out.push(Side { app, raw });
            }
        }
    }
    out
}

fn describe(running: Vec<(String, i64)>, listens: &[Side], plays: &[Side], before: &[Call]) -> Vec<Call> {
    running
        .into_iter()
        .map(|(key, since)| {
            let old = before.iter().find(|c| c.app.eq_ignore_ascii_case(&key));
            let ours: Vec<&Side> = plays.iter().filter(|s| s.app.eq_ignore_ascii_case(&key)).collect();
            let main = ours.iter().find(|s| s.raw.active).or(ours.first());
            let any = main.copied().or_else(|| listens.iter().find(|s| s.app.eq_ignore_ascii_case(&key)));
            let app = any.map(|s| s.app.clone()).or_else(|| old.map(|c| c.app.clone())).unwrap_or(key);
            Call {
                sound: any.map(|s| s.raw.exe.clone()).or_else(|| old.map(|c| c.sound.clone())).unwrap_or_else(|| app.clone()),
                name: old.map(|c| c.name.clone()).unwrap_or_else(|| friendly_name(&app)),
                pid: main.map(|s| s.raw.pid).unwrap_or(0),
                since,
                deaf: !ours.is_empty() && ours.iter().all(|s| s.raw.muted),
                volume: ours.iter().map(|s| scalar_to_percent(s.raw.volume)).max().unwrap_or(100),
                app,
            }
        })
        .collect()
}

pub fn state() -> CallState {
    let before = {
        let last = LAST.lock();
        match &*last {
            Some((at, calls)) if calls.is_empty() && at.elapsed() < IDLE => return CallState { calls: Vec::new(), muted: false },
            Some((_, calls)) => calls.clone(),
            None => Vec::new(),
        }
    };
    let calls = match enumerator() {
        None => Vec::new(),
        Some(e) => {
            let mut parents = None;
            let listens = sides(&e, eCapture, &mut parents);
            if before.is_empty() && !listens.iter().any(|s| s.raw.active) {
                TRACKS.lock().step(now_ms(), &[]);
                Vec::new()
            } else {
                let plays = sides(&e, eRender, &mut parents);
                let signs: Vec<Sign> = listens
                    .iter()
                    .map(|s| Sign { app: &s.app, talks: s.raw.active, plays: false })
                    .chain(plays.iter().map(|s| Sign { app: &s.app, talks: false, plays: s.raw.active }))
                    .collect();
                let running = TRACKS.lock().step(now_ms(), &signs);
                describe(running, &listens, &plays, &before)
            }
        }
    };
    *LAST.lock() = Some((Instant::now(), calls.clone()));
    let muted = !calls.is_empty() && super::microphone::state().muted;
    CallState { calls, muted }
}

#[derive(Default)]
struct Meter {
    sound: String,
    you: f32,
    others: f32,
}

static METER: Lazy<Mutex<Meter>> = Lazy::new(Default::default);
static STARTED: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicU64 = AtomicU64::new(0);
static T0: Lazy<Instant> = Lazy::new(Instant::now);

pub fn levels(sound: &str) -> (f32, f32) {
    ASKED.store(T0.elapsed().as_millis() as u64, Ordering::Relaxed);
    let now = {
        let mut m = METER.lock();
        if m.sound != sound {
            *m = Meter { sound: sound.to_string(), ..Default::default() };
        }
        (m.you, m.others)
    };
    if !STARTED.swap(true, Ordering::Relaxed) {
        let _ = std::thread::Builder::new().name("lucent-call".into()).spawn(listen);
    }
    now
}

fn meters(sound: &str) -> (Vec<IAudioMeterInformation>, Vec<IAudioMeterInformation>) {
    let (mut you, mut others) = (Vec::new(), Vec::new());
    let Some(e) = enumerator() else { return (you, others) };
    let same = |r: &RawSession| !r.expired && r.exe.eq_ignore_ascii_case(sound);
    for device in devices(&e, eCapture) {
        if device_sessions(&device).unwrap_or_default().iter().any(|(r, _)| r.active && same(r)) {
            if let Ok(m) = unsafe { device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) } {
                you.push(m);
            }
        }
    }
    for device in devices(&e, eRender) {
        others.extend(device_sessions(&device).unwrap_or_default().into_iter().filter(|(r, _)| same(r)).filter_map(|(_, v)| v.cast::<IAudioMeterInformation>().ok()));
    }
    (you, others)
}

fn listen() {
    let peak = |list: &[IAudioMeterInformation]| list.iter().filter_map(|m| unsafe { m.GetPeakValue() }.ok()).fold(0.0f32, f32::max).clamp(0.0, 1.0);
    let mut sound = String::new();
    let mut lists = (Vec::new(), Vec::new());
    let mut fresh = Instant::now();
    loop {
        if (T0.elapsed().as_millis() as u64).saturating_sub(ASKED.load(Ordering::Relaxed)) > 1_000 {
            lists = (Vec::new(), Vec::new());
            sound.clear();
            let mut m = METER.lock();
            (m.you, m.others) = (0.0, 0.0);
            drop(m);
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }
        let wanted = METER.lock().sound.clone();
        if wanted != sound || fresh.elapsed() > Duration::from_millis(1_500) {
            lists = meters(&wanted);
            sound = wanted;
            fresh = Instant::now();
        }
        let (you, others) = (peak(&lists.0), peak(&lists.1));
        let mut m = METER.lock();
        if m.sound == sound {
            (m.you, m.others) = (you, others);
        }
        drop(m);
        std::thread::sleep(Duration::from_millis(25));
    }
}

const LEAVE: &[&str] = &[
    "leave call", "end call", "hang up", "leave meeting", "leave huddle", "opuść rozmowę", "zakończ połączenie", "zakończ rozmowę", "rozłącz się", "opuść spotkanie", "anruf verlassen", "anruf beenden", "auflegen",
    "besprechung verlassen", "quitter l'appel", "raccrocher", "mettre fin à l'appel", "quitter la réunion", "abandonar llamada", "salir de la llamada", "colgar", "finalizar llamada", "sair da chamada", "encerrar chamada",
    "desligar", "abbandona chiamata", "abbandona la chiamata", "termina chiamata", "riaggancia", "gesprek verlaten", "gesprek beëindigen", "ophangen", "завершить звонок", "покинуть звонок", "завершити дзвінок",
    "вийти з виклику", "通話から退出", "通話を終了", "통화에서 나가기", "통화 종료", "退出通话", "结束通话", "挂断", "aramadan ayrıl", "aramayı sonlandır",
];
const LEAVE_APP: &[&str] = &["leave", "opuść", "verlassen"];
const DISCONNECT: &[&str] = &[
    "disconnect", "rozłącz", "trennen", "verbindung trennen", "desconectar", "disconnetti", "verbinding verbreken", "отключиться", "відключитися", "від'єднатися", "切断", "연결 끊기", "断开连接", "中断连接", "bağlantıyı kes",
    "قطع الاتصال",
];
const MEETINGS: &[&str] = &["meet", "discord", "teams", "whatsapp", "messenger", "jitsi", "whereby", "slack", "webex"];

fn plain(name: &str) -> String {
    name.split(['(', '（']).next().unwrap_or(name).replace(['’', 'ʼ'], "'").trim().to_lowercase()
}

fn hangs_up(name: &str, app: &str) -> bool {
    let name = plain(name);
    let name = name.as_str();
    LEAVE.contains(&name) || (is_discord(app) && DISCONNECT.contains(&name)) || (!is_browser(app) && LEAVE_APP.contains(&name))
}

fn windows_of(app: &str) -> Vec<isize> {
    unsafe extern "system" fn each(hwnd: HWND, all: LPARAM) -> BOOL {
        unsafe { (*(all.0 as *mut Vec<HWND>)).push(hwnd) };
        BOOL(1)
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut all as *mut _ as isize));
    }
    let browser = is_browser(&stem(app));
    all.into_iter()
        .filter(|&w| {
            let title = window_title(w).to_lowercase();
            !title.is_empty() && (!browser || MEETINGS.iter().any(|m| title.contains(m))) && process_image_path(window_pid(w)).is_some_and(|p| p.eq_ignore_ascii_case(app))
        })
        .map(|w| w.0 as isize)
        .collect()
}

fn button(uia: &IUIAutomation, window: isize, app: &str) -> Option<IUIAutomationElement> {
    unsafe {
        let root = uia.ElementFromHandle(HWND(window as *mut _)).ok()?;
        let cache = uia.CreateCacheRequest().ok()?;
        cache.AddProperty(UIA_NamePropertyId).ok()?;
        cache.AddProperty(UIA_BoundingRectanglePropertyId).ok()?;
        let buttons = uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &VARIANT::from(UIA_ButtonControlTypeId.0)).ok()?;
        let all = root.FindAllBuildCache(TreeScope_Descendants, &buttons, &cache).ok()?;
        (0..all.Length().ok()?)
            .filter_map(|i| all.GetElement(i).ok())
            .filter(|e| e.CachedName().is_ok_and(|n| hangs_up(&n.to_string(), app)))
            .max_by_key(|e| e.CachedBoundingRectangle().map_or(0, |r| r.bottom))
    }
}

pub fn hang_up(app: &str) -> Result<bool, String> {
    let name = stem(app);
    if name == "zoom" {
        return Ok(false);
    }
    let uia: IUIAutomation = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
    }
    .map_err(|e| e.message())?;
    if let Ok(u) = uia.cast::<IUIAutomation2>() {
        unsafe {
            let _ = u.SetConnectionTimeout(2000);
            let _ = u.SetTransactionTimeout(3000);
        }
    }
    let windows = windows_of(app);
    for wait in [0, 400, 900] {
        std::thread::sleep(Duration::from_millis(wait));
        for &w in &windows {
            let Some(b) = button(&uia, w, &name) else { continue };
            if unsafe { b.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).and_then(|i| i.Invoke()) }.is_ok() {
                TRACKS.lock().hang(app, now_ms());
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISCORD: &str = r"C:\Users\me\AppData\Local\Discord\app-1.0\Discord.exe";
    const CHROME: &str = r"C:\Program Files\Google\Chrome\Application\chrome.exe";

    fn sign(app: &str, talks: bool, plays: bool) -> Sign<'_> {
        Sign { app, talks, plays }
    }

    #[test]
    fn only_apps_that_make_calls_count() {
        for yes in ["discord", "discordptb", "discord-phoenix", "vesktop", "ferrocord", "ms-teams", "zoom", "whatsapp.root", "chrome", "firefox"] {
            assert!(makes_calls(yes), "{yes}");
        }
        for no in ["obs64", "audacity", "soundrecorder", "voicemeeter", "nvidia broadcast", "valorant", "spotify", "lucent-obsidian", ""] {
            assert!(!makes_calls(no), "{no}");
        }
        assert_eq!(stem(DISCORD), "discord");
    }

    #[test]
    fn a_call_starts_with_the_microphone_and_keeps_its_time() {
        let mut t = Tracks::default();
        assert!(t.step(0, &[sign(DISCORD, false, true)]).is_empty(), "a notification sound is no call");
        assert_eq!(t.step(1_000, &[sign(DISCORD, true, true)]), [(DISCORD.to_ascii_lowercase(), 1_000)]);
        assert_eq!(t.step(600_000, &[sign(DISCORD, true, true)])[0].1, 1_000, "the bar was hidden behind a game");
        assert_eq!(t.step(602_000, &[sign(DISCORD, false, true)])[0].1, 1_000, "muted in the app: still there");
        assert_eq!(t.step(603_000, &[])[0].1, 1_000, "another microphone is picked");
        assert_eq!(t.step(604_000, &[sign(DISCORD, true, false)])[0].1, 1_000);
        assert!(t.step(606_600, &[]).is_empty(), "over");
    }

    #[test]
    fn a_browser_that_only_plays_is_not_in_a_call() {
        let mut t = Tracks::default();
        t.step(0, &[sign(CHROME, true, true)]);
        assert_eq!(t.step(1_000, &[sign(CHROME, false, true)]).len(), 1);
        assert!(t.step(3_000, &[sign(CHROME, false, true)]).is_empty());
    }

    #[test]
    fn the_newest_call_comes_first() {
        let mut t = Tracks::default();
        t.step(0, &[sign(DISCORD, true, true)]);
        let both = t.step(1_000, &[sign(DISCORD, true, true), sign(CHROME, true, true)]);
        assert_eq!(both.iter().map(|c| c.1).collect::<Vec<_>>(), [1_000, 0]);
    }

    #[test]
    fn a_hung_up_call_goes_at_once_and_comes_back_if_it_goes_on() {
        let mut t = Tracks::default();
        t.step(0, &[sign(DISCORD, true, true)]);
        t.hang(DISCORD, 1_000);
        assert!(t.step(1_500, &[sign(DISCORD, true, true)]).is_empty());
        assert!(t.step(2_000, &[sign(DISCORD, false, true)]).is_empty());
        assert!(t.step(3_000, &[sign(DISCORD, false, true)]).is_empty(), "its goodbye sound is no call");
        assert_eq!(t.step(9_000, &[sign(DISCORD, true, true)])[0].1, 9_000, "a new call");
        t.hang(DISCORD, 10_000);
        for s in 10..14 {
            assert!(t.step(s * 1_000, &[sign(DISCORD, true, true)]).is_empty());
        }
        assert_eq!(t.step(14_000, &[sign(DISCORD, true, true)])[0].1, 9_000, "the app did not hang up");
    }

    #[test]
    fn only_a_hang_up_button_is_pressed() {
        for (name, app) in [("Disconnect", "discord"), ("Rozłącz", "discord"), ("Leave (Ctrl+Shift+H)", "ms-teams"), ("Leave call", "chrome"), ("Quitter l’appel", "ms-teams"), ("End call", "whatsapp")] {
            assert!(hangs_up(name, app), "{name}");
        }
        for (name, app) in [
            ("Disconnect", "ms-teams"), ("Disconnect", "chrome"), ("Leave", "chrome"), ("Leave Server", "discord"), ("Log Out", "discord"), ("End meeting for all", "ms-teams"), ("Mute", "discord"), ("", "discord"),
        ] {
            assert!(!hangs_up(name, app), "{name} in {app}");
        }
    }

    #[test]
    fn a_web_view_belongs_to_the_app_around_it() {
        let paths = HashMap::from([(1u32, r"C:\Apps\WhatsApp.exe"), (2, r"C:\Edge\msedgewebview2.exe"), (3, r"C:\Edge\msedgewebview2.exe")]);
        let path_of = |pid: u32| paths.get(&pid).map(|p| p.to_string());
        let mut map = Some(HashMap::from([(3u32, 2u32), (2, 1), (1, 99)]));
        assert_eq!(host(3, paths[&3], &mut map, path_of), r"C:\Apps\WhatsApp.exe");
        assert_eq!(host(7, DISCORD, &mut map, path_of), DISCORD);
        let mut lost = Some(HashMap::new());
        assert_eq!(host(3, paths[&3], &mut lost, path_of), paths[&3]);
    }

    #[test]
    fn a_call_is_described_by_its_sound() {
        let raw = |pid: u32, active: bool, volume: f32, muted: bool| RawSession { pid, exe: DISCORD.into(), is_system: false, active, expired: false, volume, muted };
        let side = |raw: RawSession| Side { app: DISCORD.into(), raw };
        let plays = [side(raw(5, false, 0.4, true)), side(raw(6, true, 0.8, true))];
        let c = describe(vec![(DISCORD.to_ascii_lowercase(), 42)], &[side(raw(4, true, 1.0, false))], &plays, &[]);
        assert_eq!((c[0].app.as_str(), c[0].pid, c[0].since, c[0].deaf, c[0].volume), (DISCORD, 6, 42, true, 80));
        let gone = describe(vec![(DISCORD.to_ascii_lowercase(), 42)], &[], &[], &c);
        assert_eq!((gone[0].app.as_str(), gone[0].name.as_str(), gone[0].pid, gone[0].deaf), (DISCORD, c[0].name.as_str(), 0, false));
    }

    #[test]
    fn this_pc_can_be_asked() {
        let s = state();
        assert!(s.calls.iter().all(|c| !c.app.is_empty() && c.since > 0));
        levels("nobody.exe");
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(levels("nobody.exe"), (0.0, 0.0));
        assert_eq!(hang_up(r"C:\nowhere\nobody.exe"), Ok(false));
    }
}
