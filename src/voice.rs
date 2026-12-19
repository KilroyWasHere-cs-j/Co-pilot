//! Voice mode: push-to-talk -> microphone -> whisper.cpp (speech-to-text)
//! -> Claude (`Conversation::ask`) -> Windows SAPI (text-to-speech).
//!
//! The pieces, in the order a spoken question flows through them:
//!
//! 1. [`PttKey`] / [`is_down`]   - poll a global keyboard key (works while DCS has focus).
//! 2. [`Recorder`]               - captures the microphone while the key is held.
//! 3. [`transcribe`]             - runs the `whisper-cli.exe` subprocess on a temp .wav.
//! 4. `Conversation::ask`        - (in query_model.rs) sends the text to Claude.
//! 5. [`Speaker`]                - speaks the reply through a persistent PowerShell
//!                                 process using Windows' built-in `System.Speech` voices.
//!
//! Everything here is Windows-specific (GetAsyncKeyState, PowerShell/SAPI), which is
//! fine because DCS World itself is Windows-only.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, ChildStdin, Command};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use tokio::sync::mpsc::UnboundedReceiver;

use crate::callouts::LOADMASTER;
use crate::callouts::Callout;
use crate::assistant::Assistant;

// ---------------------------------------------------------------------------
// Configuration. Paths are relative to the working directory (the repo root,
// where you run `cargo run`). The `tools/` folder is gitignored and holds the
// downloaded whisper.cpp binary and speech model.
// ---------------------------------------------------------------------------

/// whisper.cpp command-line program (CPU build, so it never fights DCS for the GPU).
const WHISPER_EXE: &str = "tools/whisper/Release/whisper-cli.exe";
/// Speech model. "base.en" = English only, ~150 MB, ~1 s per short phrase on CPU.
const WHISPER_MODEL: &str = "tools/models/ggml-base.en.bin";
/// Text given to whisper as "what was said just before". This biases it toward
/// our jargon so "nacelle" doesn't become "now cell" and "FADEC" doesn't become "fade ack".
const WHISPER_PROMPT: &str = "C-130J co-pilot. Checklist, nacelle shutoff valve, FADEC, PLA, MGT, NG, \
bleed air, APU, engine control switch, flaps, landing gear, airdrop, CARP, TACAN.";
/// Presses shorter than this are treated as accidental taps and ignored.
const MIN_PRESS: Duration = Duration::from_millis(300);

// ---------------------------------------------------------------------------
// 1. Push-to-talk key
// ---------------------------------------------------------------------------

/// A global key we poll. `vk` is a Windows virtual-key code.
pub struct PttKey {
    pub name: String,
    pub vk: i32,
}

impl PttKey {
    /// Reads the `COPILOT_PTT_KEY` environment variable (default `rctrl`).
    ///
    /// Supported names: rctrl, lctrl, rshift, lshift, ralt, lalt, capslock,
    /// scrolllock, pause, insert, f1..f24. Tip: F13-F24 do not exist on normal
    /// keyboards, which makes them ideal targets for a HOTAS button binding because
    /// they never collide with DCS key commands.
    pub fn from_env() -> Result<Self> {
        let name = std::env::var("COPILOT_PTT_KEY").unwrap_or_else(|_| "rctrl".into());
        let lower = name.to_lowercase();
        let vk = match lower.as_str() {
            "rctrl" => VK_RCONTROL,
            "lctrl" => VK_LCONTROL,
            "rshift" => VK_RSHIFT,
            "lshift" => VK_LSHIFT,
            "ralt" => VK_RMENU,
            "lalt" => VK_LMENU,
            "capslock" => VK_CAPITAL,
            "scrolllock" => VK_SCROLL,
            "pause" => VK_PAUSE,
            "insert" => VK_INSERT,
            // Function keys: VK_F1 is 0x70 and F1..F24 are consecutive.
            f if f.starts_with('f') && f[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) => {
                VK_F1 + (f[1..].parse::<u16>().unwrap() - 1)
            }
            other => bail!("unknown COPILOT_PTT_KEY '{other}'"),
        };
        Ok(Self { name, vk: vk as i32 })
    }
}

/// True while the key is physically held. `GetAsyncKeyState` reads the live key
/// state system-wide, so it works even when DCS (not this program) has focus.
/// The high bit (0x8000) means "currently down".
fn is_down(vk: i32) -> bool {
    // SAFETY: GetAsyncKeyState takes a plain integer and has no memory-safety preconditions.
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}

// ---------------------------------------------------------------------------
// 2. Microphone recorder
// ---------------------------------------------------------------------------

/// Captures the default microphone.
///
/// The audio stream stays open for the whole session (opening a device on every
/// key press adds noticeable lag), but samples are only *kept* while `recording`
/// is true. Audio outside a key press is discarded immediately, never stored.
///
/// `cpal::Stream` is not `Send`, so it lives on a dedicated OS thread that parks
/// forever; this struct only holds the shared flag/buffer used to talk to it.
pub struct Recorder {
    recording: Arc<AtomicBool>,
    samples: Arc<Mutex<Vec<f32>>>,
    /// Native sample rate of the mic (e.g. 48000). whisper-cli resamples to 16 kHz itself.
    pub sample_rate: u32,
}

impl Recorder {
    pub fn start() -> Result<Self> {
        let recording = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(Vec::new()));
        // The audio thread reports back (sample rate, or an error message) through this channel.
        let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<u32, String>>();

        let (rec, buf) = (recording.clone(), samples.clone());
        std::thread::spawn(move || match open_mic(rec, buf) {
            Ok((stream, rate)) => {
                let _ = tx.send(Ok(rate));
                // Keep `stream` alive (dropping it stops capture) by parking this thread forever.
                let _keep_alive = stream;
                loop {
                    std::thread::park();
                }
            }
            Err(e) => {
                let _ = tx.send(Err(format!("{e:#}")));
            }
        });

        let sample_rate = rx
            .recv()
            .context("audio thread died")?
            .map_err(|e| anyhow!("could not open microphone: {e}"))?;
        Ok(Self { recording, samples, sample_rate })
    }

    /// Begin keeping samples (discarding anything from a previous press).
    pub fn begin(&self) {
        self.samples.lock().unwrap().clear();
        self.recording.store(true, Ordering::Relaxed);
    }

    /// Stop keeping samples and hand back everything captured since `begin`.
    pub fn end(&self) -> Vec<f32> {
        self.recording.store(false, Ordering::Relaxed);
        std::mem::take(&mut *self.samples.lock().unwrap())
    }
}

/// Opens the default input device and starts streaming into `samples`.
fn open_mic(recording: Arc<AtomicBool>, samples: Arc<Mutex<Vec<f32>>>) -> Result<(cpal::Stream, u32)> {
    use cpal::SampleFormat;
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let device = cpal::default_host().default_input_device().context("no default input device")?;
    let supported = device.default_input_config()?;
    let rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();

    // Mics deliver f32, i16 or u16 depending on the driver; `build` is generic over
    // the sample type and converts everything to f32 in -1.0..1.0.
    let stream = match format {
        SampleFormat::F32 => build::<f32>(&device, &config, channels, recording, samples)?,
        SampleFormat::I16 => build::<i16>(&device, &config, channels, recording, samples)?,
        SampleFormat::U16 => build::<u16>(&device, &config, channels, recording, samples)?,
        other => bail!("unsupported microphone sample format {other:?}"),
    };
    stream.play()?;
    Ok((stream, rate))
}

/// Builds the input stream for one concrete sample type `T`.
fn build<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    recording: Arc<AtomicBool>,
    samples: Arc<Mutex<Vec<f32>>>,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    use cpal::traits::DeviceTrait;
    let stream = device.build_input_stream(
        config,
        // Called by the audio driver on its own thread with each chunk of audio.
        move |data: &[T], _| {
            if !recording.load(Ordering::Relaxed) {
                return; // key not held: throw the audio away
            }
            let mut buf = samples.lock().unwrap();
            // Audio arrives interleaved (L R L R ...). Average each frame down to mono.
            for frame in data.chunks(channels) {
                let sum: f32 = frame.iter().map(|s| s.to_sample::<f32>()).sum();
                buf.push(sum / channels as f32);
            }
        },
        |e| eprintln!("microphone error: {e}"),
        None, // no timeout
    )?;
    Ok(stream)
}

/// Writes mono f32 samples as a 16-bit PCM .wav file.
fn write_wav(path: &Path, samples: &[f32], rate: u32) -> Result<()> {
    let spec = hound::WavSpec { channels: 1, sample_rate: rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(path, spec)?;
    for s in samples {
        // Clamp first so a loud peak saturates instead of wrapping around.
        w.write_sample((s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)?;
    }
    w.finalize()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. Speech-to-text (whisper.cpp subprocess)
// ---------------------------------------------------------------------------

/// Transcribes a .wav file by running whisper-cli and capturing its stdout.
/// Returns `None` when nothing intelligible was heard.
pub async fn transcribe(wav: &Path) -> Result<Option<String>> {
    let out = Command::new(WHISPER_EXE)
        .args(["-m", WHISPER_MODEL, "-f"])
        .arg(wav)
        // -nt: no timestamps   -np: print only the result   -t 4: use 4 CPU threads
        // (leaves the rest of the CPU for DCS).
        .args(["-nt", "-np", "-t", "4", "--prompt", WHISPER_PROMPT])
        .output()
        .await
        .with_context(|| format!("could not run {WHISPER_EXE} (see docs/USER_GUIDE.md for setup)"))?;
    if !out.status.success() {
        bail!("whisper failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // For silence/noise whisper emits tags like "[BLANK_AUDIO]" or "(silence)": treat as nothing.
    let is_tag = (text.starts_with('[') && text.ends_with(']')) || (text.starts_with('(') && text.ends_with(')'));
    Ok(if text.is_empty() || is_tag { None } else { Some(text) })
}

// ---------------------------------------------------------------------------
// 5. Text-to-speech (persistent PowerShell: Piper if installed, else Windows System.Speech)
// ---------------------------------------------------------------------------

/// Speaks text aloud.
///
/// Starting PowerShell + loading the speech assembly takes ~0.5 s, so we start it
/// once and keep it running. It reads one line from stdin at a time and speaks it.
/// Interrupting speech = killing that process; it is restarted on the next `say`.
pub struct Speaker {
    child: Option<(Child, ChildStdin)>,
    /// The second crew voice: another Piper voice if installed, else the Windows voice.
    loadmaster: bool,
}

impl Speaker {
    pub fn new() -> Self {
        Self { child: None, loadmaster: false }
    }

    pub fn loadmaster() -> Self {
        Self { child: None, loadmaster: true }
    }

    /// Queue `text` to be spoken (returns immediately; speech happens in the background).
    pub async fn say(&mut self, text: &str) -> Result<()> {
        if self.child.is_none() {
            self.child = Some(spawn_tts(self.loadmaster)?);
        }
        // Claude is told not to use markdown, but strip the common symbols in case it does,
        // and flatten newlines because the helper treats each line as a separate utterance.
        let clean: String = text.chars().filter(|c| !"*#_`".contains(*c)).collect::<String>().replace(['\r', '\n'], " ");
        let (_, stdin) = self.child.as_mut().unwrap();
        stdin.write_all(clean.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    /// Cut off speech immediately (used when the pilot starts talking).
    pub fn stop(&mut self) {
        // Dropping the Child kills it because we set `kill_on_drop(true)` at spawn.
        self.child = None;
    }
}

/// Piper (a free neural voice that runs locally) sounds far more natural than the Windows voices.
const PIPER_EXE: &str = "tools/piper/piper.exe";

/// The Piper voice to use: `COPILOT_PIPER_VOICE` (path to an .onnx file), else the first .onnx in
/// `dir`. A voice only works with its `.onnx.json` settings file beside it.
fn piper_voice(dir: &Path, loadmaster: bool) -> Option<PathBuf> {
    let usable = |p: &PathBuf| p.extension().is_some_and(|e| e == "onnx") && PathBuf::from(format!("{}.json", p.display())).exists();
    let chosen = if loadmaster { "COPILOT_LOADMASTER_VOICE" } else { "COPILOT_PIPER_VOICE" };
    if let Some(v) = std::env::var_os(chosen) {
        return Some(PathBuf::from(v)).filter(usable);
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(usable).collect();
    found.sort();
    found.into_iter().nth(usize::from(loadmaster))
}

/// PowerShell helper for Piper. Piper stays running (so the voice loads once), writes one .wav per
/// input line and prints its path, which we play. Killing PowerShell stops playback, and Piper
/// exits when its input closes.
fn piper_script(exe: &Path, model: &Path, out_dir: &Path) -> String {
    let q = |p: &Path| p.display().to_string().replace('\'', "''");
    format!(
        "$i = New-Object System.Diagnostics.ProcessStartInfo; $i.FileName = '{}'; \
         $i.Arguments = '--model \"{}\" --output_dir \"{}\"'; $i.UseShellExecute = $false; \
         $i.RedirectStandardInput = $true; $i.RedirectStandardOutput = $true; \
         $p = [System.Diagnostics.Process]::Start($i); \
         while (($l = [Console]::In.ReadLine()) -ne $null) {{ if ($l.Trim()) {{ \
         $p.StandardInput.WriteLine($l); $p.StandardInput.Flush(); $w = $p.StandardOutput.ReadLine(); \
         (New-Object System.Media.SoundPlayer $w).PlaySync(); Remove-Item $w }} }}",
        q(exe), q(model), q(out_dir)
    )
}

fn spawn_tts(loadmaster: bool) -> Result<(Child, ChildStdin)> {
    let exe = Path::new(PIPER_EXE);
    let neural = exe.exists().then(|| piper_voice(Path::new("tools/models"), loadmaster)).flatten();
    // Optional: COPILOT_VOICE="Microsoft Zira Desktop" picks a specific installed voice.
    // Single quotes in the name are doubled so they can't break out of the PowerShell string.
    let select = match std::env::var("COPILOT_VOICE").ok().filter(|_| !loadmaster).ok_or(()) {
        Ok(v) => format!("$s.SelectVoice('{}');", v.replace('\'', "''")),
        Err(_) => String::new(),
    };
    // The whole helper program: speak every line we receive on stdin until it closes.
    let script = if let Some(model) = neural {
        let out_dir = std::env::temp_dir().join("copilot_tts");
        std::fs::create_dir_all(&out_dir).context("creating the speech temp folder")?;
        // Piper needs a full path: its own folder holds the data files it loads.
        let full = |p: &Path| std::path::absolute(p).context("resolving a voice path");
        piper_script(&full(exe)?, &full(&model)?, &out_dir)
    } else {
        format!(
            "Add-Type -AssemblyName System.Speech; \
             $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; {select} \
             while (($l = [Console]::In.ReadLine()) -ne $null) {{ if ($l.Trim()) {{ $s.Speak($l) }} }}"
        )
    };
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("could not start PowerShell for text-to-speech")?;
    let stdin = child.stdin.take().context("no stdin on tts process")?;
    Ok((child, stdin))
}

#[cfg(test)]
mod tts_tests {
    use super::*;

    #[test]
    fn acknowledgements_skip_comments_and_do_not_repeat() {
        let file = "# note\nHang on.\n\nStandby.\n";
        assert_eq!(pick_ack(file, "", 0).as_deref(), Some("Hang on."));
        assert_eq!(pick_ack(file, "Hang on.", 0).as_deref(), Some("Standby."));
        assert_eq!(pick_ack("Standby.", "Standby.", 7).as_deref(), Some("Standby."));
        assert_eq!(pick_ack("# only a note", "", 3), None);
    }

    #[test]
    fn thanks_and_greetings_are_small_talk() {
        for s in ["Cheers, thanks.", "Roger that.", "Good job, mate!"] {
            assert!(is_small_talk(s), "{s}");
        }
        for s in ["How do I step to the next waypoint?", "Okay, what's my fuel?"] {
            assert!(!is_small_talk(s), "{s}");
        }
    }

    #[test]
    fn picks_a_piper_voice_only_with_its_settings_file() {
        let dir = std::env::temp_dir().join("copilot_voice_test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.onnx"), "").unwrap();
        std::fs::write(dir.join("b.onnx"), "").unwrap();
        std::fs::write(dir.join("b.onnx.json"), "").unwrap();
        assert_eq!(piper_voice(&dir, false), Some(dir.join("b.onnx")));
        assert_eq!(piper_voice(&dir, true), None, "one voice installed: loadmaster uses Windows");
        let s = piper_script(Path::new("C:/it's/piper.exe"), &dir.join("b.onnx"), &dir);
        assert!(s.contains("it''s") && s.contains("--output_dir"), "{s}");
    }
}

// ---------------------------------------------------------------------------
// The voice loop
// ---------------------------------------------------------------------------

/// Runs forever: hold the key, talk, release, hear the answer.
pub async fn run(convo: &mut Assistant, mut callouts: UnboundedReceiver<Callout>) -> Result<()> {
    // Fail early (with a clear message) if the speech tools aren't installed.
    for p in [WHISPER_EXE, WHISPER_MODEL] {
        if !Path::new(p).exists() {
            bail!("missing {p} - see docs/USER_GUIDE.md, section 'Voice setup'");
        }
    }
    let key = PttKey::from_env()?;
    let rec = Recorder::start()?;
    let mut tts = Speaker::new();
    let mut loadmaster = Speaker::loadmaster();
    let wav: PathBuf = std::env::temp_dir().join("copilot_ptt.wav");

    println!("Voice mode. Hold [{}] to talk, release to send. Ctrl+C to quit.", key.name);
    let mut was_down = false;
    let mut last_ack = String::new();
    let mut pressed_at = Instant::now();

    loop {
        // 20 ms polling = 50 checks/second: instant-feeling, negligible CPU.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let down = is_down(key.vk);

        // Deliver proactive callouts that arrived since the last tick.
        while let Ok(c) = callouts.try_recv() {
            // Never talk over the pilot: while the key is held, callouts are dropped
            // (they would be stale by the time the pilot finishes anyway).
            if down {
                continue;
            }
            println!("[callout{}] {}", if c.urgent { "!" } else { "" }, c.text);
            if c.urgent {
                tts.stop(); // warnings cut off whatever is being said
                loadmaster.stop();
            }
            match c.text.strip_prefix(LOADMASTER) {
                Some(line) => {
                    let _ = loadmaster.say(line).await;
                }
                None => {
                    let _ = tts.say(&c.text).await;
                }
            }
        }

        if down && !was_down {
            // Key just went down. Shut the co-pilot up (so it doesn't talk over you) and start recording.
            tts.stop();
            loadmaster.stop();
            rec.begin();
            pressed_at = Instant::now();
            println!("[listening...]");
        } else if !down && was_down {
            // Key just released: process what was said.
            let samples = rec.end();
            if pressed_at.elapsed() >= MIN_PRESS {
                if let Err(e) = handle_utterance(convo, &mut tts, &samples, rec.sample_rate, &wav, &mut last_ack).await {
                    eprintln!("error: {e:#}");
                    let _ = tts.say("Say again, I had a problem.").await;
                }
            }
        }
        was_down = down;
    }
}

/// Lines spoken while an answer is being worked out; the pilot edits them in this file.
const ACK_FILE: &str = "acknowledgements.txt";
/// Answers quicker than this (checklists, switches, navigation) need no "hang on" first.
const ACK_AFTER: Duration = Duration::from_millis(400);

/// "Cheers, thanks" or "roger that": nothing to work on, so no "standby" first.
fn is_small_talk(said: &str) -> bool {
    const WORDS: &[&str] = &[
        "cheers", "thanks", "thank", "you", "ta", "ok", "okay", "roger", "copy", "that", "good", "great", "nice",
        "cool", "perfect", "awesome", "lovely", "job", "one", "work", "man", "mate", "boss", "buddy", "copilot",
        "hi", "hello", "hey", "morning", "evening", "night", "goodnight", "bye", "later", "see", "ya", "very",
        "much", "so", "all", "right", "alright", "yeah", "yep", "yup", "no", "worries",
    ];
    said.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).all(|w| WORDS.contains(&w))
}

/// Picks a line from the file's text, never the same one twice running. `seed` supplies the chance.
fn pick_ack(file: &str, last: &str, seed: usize) -> Option<String> {
    let lines: Vec<&str> = file.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    let fresh: Vec<&str> = lines.iter().copied().filter(|l| *l != last).collect();
    let from = if fresh.is_empty() { lines } else { fresh };
    from.get(seed % from.len().max(1)).map(|l| l.to_string())
}

/// One full turn: audio -> text -> Claude -> speech.
async fn handle_utterance(convo: &mut Assistant, tts: &mut Speaker, samples: &[f32], rate: u32, wav: &Path, last_ack: &mut String) -> Result<()> {
    write_wav(wav, samples, rate)?;
    let Some(text) = transcribe(wav).await? else {
        println!("[heard nothing]");
        return Ok(());
    };
    println!("you> {text}");
    let answer = convo.ask(&text);
    tokio::pin!(answer);
    let reply = tokio::select! {
        r = &mut answer => r?,
        _ = tokio::time::sleep(ACK_AFTER), if !is_small_talk(&text) => {
            let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos() as usize / 100);
            if let Some(ack) = pick_ack(&std::fs::read_to_string(ACK_FILE).unwrap_or_default(), last_ack, seed) {
                println!("copilot> {ack}");
                tts.say(&ack).await?;
                *last_ack = ack;
            }
            answer.await?
        }
    };
    println!("copilot> {reply}\n");
    tts.say(&reply).await
}
