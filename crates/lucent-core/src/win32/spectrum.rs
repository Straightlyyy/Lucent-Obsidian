use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use parking_lot::Mutex;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};

pub const BANDS: usize = 64;
const RATE: u32 = 32_000;
const SIZE: usize = 2048;
const HOP: usize = 512;

static BARS: Mutex<[f32; BANDS]> = Mutex::new([0.0; BANDS]);
static STARTED: AtomicBool = AtomicBool::new(false);
static ASKED: AtomicU64 = AtomicU64::new(0);
static T0: Lazy<Instant> = Lazy::new(Instant::now);

fn now_ms() -> u64 {
    T0.elapsed().as_millis() as u64
}

pub fn bars() -> [f32; BANDS] {
    ASKED.store(now_ms(), Ordering::Relaxed);
    if !STARTED.swap(true, Ordering::Relaxed) {
        let _ = std::thread::Builder::new().name("lucent-spectrum".into()).spawn(run);
    }
    std::mem::replace(&mut *BARS.lock(), [0.0; BANDS])
}

fn wanted() -> bool {
    now_ms().saturating_sub(ASKED.load(Ordering::Relaxed)) < 1500
}

fn run() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    loop {
        if !wanted() {
            std::thread::sleep(Duration::from_millis(200));
        } else if hear().is_err() {
            std::thread::sleep(Duration::from_secs(2));
        }
    }
}

fn output(devices: &IMMDeviceEnumerator) -> windows::core::Result<(windows::Win32::Media::Audio::IMMDevice, String)> {
    unsafe {
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let id = device.GetId()?;
        let name = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok((device, name))
    }
}

fn hear() -> windows::core::Result<()> {
    let format = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 1, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * 2, nBlockAlign: 2, wBitsPerSample: 16, cbSize: 0 };
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let (device, name) = output(&devices)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, &format, None)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut sound = vec![0.0f32; SIZE];
        let (mut fresh, mut looked) = (0usize, Instant::now());
        let done = loop {
            if !wanted() {
                break Ok(());
            }
            if looked.elapsed() > Duration::from_secs(2) {
                looked = Instant::now();
                if output(&devices).map(|o| o.1) != Ok(name.clone()) {
                    break Ok(());
                }
            }
            match drain(&capture, &mut sound) {
                Ok(n) => fresh += n,
                Err(e) => break Err(e),
            }
            if fresh >= HOP {
                fresh = 0;
                sound.drain(..sound.len() - SIZE);
                let now = bands(&sound);
                BARS.lock().iter_mut().zip(now).for_each(|(b, v)| *b = b.max(v));
            }
            std::thread::sleep(Duration::from_millis(8));
        };
        let _ = client.Stop();
        done
    }
}

unsafe fn drain(capture: &IAudioCaptureClient, out: &mut Vec<f32>) -> windows::core::Result<usize> {
    let mut read = 0;
    unsafe {
        while capture.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
            capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let n = frames as usize;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                out.resize(out.len() + n, 0.0);
            } else {
                out.extend(std::slice::from_raw_parts(data as *const i16, n).iter().map(|s| *s as f32 / 32768.0));
            }
            capture.ReleaseBuffer(frames)?;
            read += n;
        }
    }
    Ok(read)
}

pub fn bands(sound: &[f32]) -> [f32; BANDS] {
    use std::f32::consts::PI;
    let (mut re, mut im) = (vec![0.0f32; SIZE], vec![0.0f32; SIZE]);
    for (i, s) in sound.iter().rev().take(SIZE).enumerate() {
        re[SIZE - 1 - i] = s * (0.5 - 0.5 * (2.0 * PI * i as f32 / SIZE as f32).cos());
    }
    fft(&mut re, &mut im);
    let power: Vec<f32> = (0..SIZE / 2).map(|i| (re[i] * re[i] + im[i] * im[i]) * (4.0 / SIZE as f32).powi(2)).collect();
    let hz = RATE as f32 / SIZE as f32;
    let edge = |n: f32| 40.0 * (14_000.0f32 / 40.0).powf(n / BANDS as f32) / hz;
    std::array::from_fn(|n| {
        let (from, to) = (edge(n as f32), edge(n as f32 + 1.0));
        let top = if to - from < 1.5 {
            let (at, x) = (((from + to) / 2.0).floor() as usize, ((from + to) / 2.0).fract());
            power[at] * (1.0 - x) + power[at + 1] * x
        } else {
            power[from.round() as usize..(to.round() as usize).min(power.len())].iter().copied().fold(0.0, f32::max)
        };
        let tilt = 3.5 * ((from + to) / 2.0 * hz / 1000.0).log2();
        ((10.0 * (top + 1e-12).log10() + tilt + 66.0) / 60.0).clamp(0.0, 1.0)
    })
}

fn fft(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let turn = -2.0 * std::f32::consts::PI / len as f32;
        let twist: Vec<(f32, f32)> = (0..len / 2).map(|k| ((turn * k as f32).cos(), (turn * k as f32).sin())).collect();
        for start in (0..n).step_by(len) {
            for (k, (c, s)) in twist.iter().enumerate() {
                let (a, b) = (start + k, start + k + len / 2);
                let (x, y) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                (re[b], im[b]) = (re[a] - x, im[a] - y);
                re[a] += x;
                im[a] += y;
            }
        }
        len <<= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_low_note_lifts_the_left_bars_and_a_high_one_the_right() {
        let tone = |hz: f32| (0..SIZE).map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / RATE as f32).sin()).collect::<Vec<_>>();
        let top = |hz: f32| bands(&tone(hz)).iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
        assert!(top(60.0) < 8, "{}", top(60.0));
        assert!((30..42).contains(&top(1000.0)), "{}", top(1000.0));
        assert!(top(9000.0) > 54, "{}", top(9000.0));
        assert!(bands(&vec![0.0; SIZE]).iter().all(|b| *b == 0.0));
        assert!(bands(&tone(1000.0))[2] < 0.35);
    }
}
