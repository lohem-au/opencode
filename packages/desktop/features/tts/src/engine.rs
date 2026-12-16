//! The TTS worker: speaks reply text through the macOS native speech engine
//! (AVSpeechSynthesizer) in sentence-sized chunks, mirroring the legacy Web
//! Speech add-on: chunks are read one after another so sentences get natural
//! pauses, the voice is picked with the legacy preference order (Karen/en-AU
//! first), and a live speed change cancels the in-flight chunk and resumes it
//! at the new rate instead of restarting the whole message.
//!
//! The worker command loop stays serial and responsive: reading runs in its
//! own walker thread, so `Stop` is always handled promptly. The AVSpeech FFI
//! (create, speak, stop, poll) all runs on the walker thread — the
//! synthesizer is not thread-safe — while `Stop`/`Speed` coordinate through
//! atomics. Non-macOS builds fail the command with `Failed` and the button
//! reverts.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Commands the worker accepts. `Speak` reads `text` at `speed`; `Speed`
/// resumes the current chunk at the new multiplier (live change);
/// `Stop` halts the reading.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Cmd {
    Speak { text: String, speed: f32 },
    Speed { speed: f32 },
    Stop,
}

/// Events the worker pushes back for [`crate::poll`] to fold into the state.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
    /// The reading finished (or a `Stop` landed): reading is over.
    Done,
    /// The reading could not start (empty text or non-macOS); the button
    /// reverts to idle.
    Failed,
}

struct Worker {
    cmd: Sender<Cmd>,
    events: Mutex<Vec<Event>>,
}

static WORKER: OnceLock<Mutex<Worker>> = OnceLock::new();
/// Live speed multiplier (f32 bits), updated by the Speed command so the
/// walker always (re)spawns chunks at the newest rate.
static SPEED: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
/// True while the walker thread is mid-reading.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// Set by `Speed`: the walker cancels the in-flight chunk and resumes it at
/// the new rate.
static RESUMED: AtomicBool = AtomicBool::new(false);
/// Walker generation ticket. Each `Speak` bumps it; the walker it spawns
/// carries the ticket and exits when a newer `Speak` supersedes it.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Ensures the worker thread exists, then enqueues `cmd`. Safe from any thread.
fn dispatch(cmd: Cmd) {
    let worker = WORKER.get_or_init(|| {
        let (cmd, rx) = channel();
        std::thread::Builder::new()
            .name("opencode-tts".into())
            .spawn(move || run(rx))
            .ok();
        Mutex::new(Worker { cmd, events: Mutex::new(Vec::new()) })
    });
    let guard = worker.lock().unwrap_or_else(|e| e.into_inner());
    let _ = guard.cmd.send(cmd);
}

/// Push an event onto the queue [`crate::poll`] drains.
fn push(event: Event) {
    if let Some(worker) = WORKER.get() {
        let guard = worker.lock().unwrap_or_else(|e| e.into_inner());
        guard.events.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }
}

/// Public entry the desktop host calls when the speaker button is pressed:
/// read `text` aloud at the `speed` multiplier (1.0 normal, up to 2.0 fast).
pub fn speak(text: &str, speed: f32) {
    dispatch(Cmd::Speak { text: text.to_owned(), speed });
}

/// Public entry for the speed control: if something is being read, cancel the
/// in-flight chunk and resume it at `speed`; otherwise record the multiplier
/// for the next press.
pub fn set_speed(speed: f32) {
    dispatch(Cmd::Speed { speed });
}

/// Public entry for the stop affordance: halt any reading audio.
pub fn stop() {
    dispatch(Cmd::Stop);
}

/// Drain pending events for [`crate::poll`] to fold into the state.
pub(crate) fn drain() -> Vec<Event> {
    let Some(worker) = WORKER.get() else { return Vec::new() };
    let guard = worker.lock().unwrap_or_else(|e| e.into_inner());
    let mut events = guard.events.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *events)
}

/// The worker command loop: serial and always responsive to `Stop`. Reading
/// itself runs in a walker thread spawned per utterance on macOS.
fn run(rx: Receiver<Cmd>) {
    for cmd in rx {
        match cmd {
            Cmd::Speak { text, speed } => {
                SPEED.store(speed.to_bits(), Ordering::Release);
                RESUMED.store(false, Ordering::Release);
                let chunks = split_chunks(&text);
                if chunks.is_empty() {
                    push(Event::Failed);
                    continue;
                }
                let ticket = next_ticket();
                RUNNING.store(true, Ordering::Release);
                std::thread::Builder::new()
                    .name("opencode-tts-chunks".into())
                    .spawn(move || walk(chunks, ticket))
                    .ok();
            }
            Cmd::Speed { speed } => {
                SPEED.store(speed.to_bits(), Ordering::Release);
                if RUNNING.load(Ordering::Acquire) {
                    RESUMED.store(true, Ordering::Release);
                }
            }
            Cmd::Stop => {
                cancel_current();
                RUNNING.store(false, Ordering::Release);
                push(Event::Done);
            }
        }
    }
}

/// macOS walker: reads `chunks` one after another on the walker thread, the
/// only thread that touches the AVSpeech objects. Stops when a newer `Speak`
/// supersedes this ticket; resumes the current chunk when a live speed change
/// landed mid-chunk; pushes `Done` when all chunks are read.
#[cfg(target_os = "macos")]
fn walk(chunks: Vec<String>, ticket: u64) {
    let synthesizer = AVSpeechSynthesizer::new();
    let voice = pick_voice();
    let mut idx = 0;
    while idx < chunks.len() {
        if GENERATION.load(Ordering::Acquire) != ticket {
            stop_speaking(&synthesizer);
            RUNNING.store(false, Ordering::Release);
            return;
        }
        if RESUMED.swap(false, Ordering::AcqRel) {
            stop_speaking(&synthesizer);
        }
        let rate = (f32::from_bits(SPEED.load(Ordering::Acquire)) * 0.5).clamp(0.0, 1.0);
        let text = NSString::from_str(&chunks[idx]);
        let utterance = AVSpeechUtterance::speechUtteranceWithString(&text);
        utterance.setRate(rate);
        if let Some(voice) = &voice {
            utterance.setVoice(voice);
        }
        synthesizer.speakUtterance(&utterance);
        // Let synthesis start before polling `isSpeaking`, and wait for the
        // chunk to finish (or a Stop/Speed land).
        std::thread::sleep(Duration::from_millis(60));
        let mut resumed = false;
        while synthesizer.isSpeaking() {
            if GENERATION.load(Ordering::Acquire) != ticket {
                stop_speaking(&synthesizer);
                RUNNING.store(false, Ordering::Release);
                return;
            }
            if RESUMED.swap(false, Ordering::AcqRel) {
                stop_speaking(&synthesizer);
                resumed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if resumed {
            continue;
        }
        idx += 1;
    }
    stop_speaking(&synthesizer);
    RUNNING.store(false, Ordering::Release);
    push(Event::Done);
}

/// Non-macOS walker: no native speech engine; fail so the button reverts.
#[cfg(not(target_os = "macos"))]
fn walk(_chunks: Vec<String>, _ticket: u64) {
    RUNNING.store(false, Ordering::Release);
    push(Event::Failed);
}

/// Supersede the current walker ticket so it halts and exits.
fn cancel_current() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

#[cfg(target_os = "macos")]
fn stop_speaking(synthesizer: &AVSpeechSynthesizer) {
    synthesizer.stopSpeakingAtBoundary(AV_SPEECH_BOUNDARY_IMMEDIATE);
}

/// Next generation ticket (unique per spawn while spawns are serialised).
fn next_ticket() -> u64 {
    GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
}

/// Split cleaned text into sentence-sized chunks: sentences of 300 chars or
/// less are kept whole; longer ones are split on word boundaries into ~250-char
/// chunks. Mirrors the legacy `splitText`.
fn split_chunks(text: &str) -> Vec<String> {
    let cleaned = clean(text);
    if cleaned.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for sentence in split_sentences(&cleaned) {
        if sentence.chars().count() <= 300 {
            out.push(sentence);
            continue;
        }
        let mut cur = String::new();
        for word in sentence.split_whitespace() {
            if !cur.is_empty() && (cur.chars().count() + 1 + word.chars().count()) > 250 {
                out.push(std::mem::take(&mut cur));
            }
            if cur.is_empty() {
                cur.push_str(word);
            } else {
                cur.push(' ');
                cur.push_str(word);
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

/// Collapse all whitespace runs to single spaces and trim (legacy `cleanText`).
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Split on sentence-ending punctuation followed by whitespace (legacy
/// `(?<=[.!?…])\s+`); the punctuation stays with its sentence.
fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut punct = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if punct {
                out.push(std::mem::take(&mut cur));
                punct = false;
            }
            continue;
        }
        cur.push(ch);
        punct = matches!(ch, '.' | '!' | '?' | '…');
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(target_os = "macos")]
mod av {
    use objc2::rc::Retained;
    use objc2_foundation::{NSArray, NSString, NSObject};

    // AVSpeechBoundary enum: 0 = immediate, 1 = word.
    type AVSpeechBoundary = i64;
    pub const AV_SPEECH_BOUNDARY_IMMEDIATE: AVSpeechBoundary = 0;

    // Link the framework so its Objective-C classes are registered at startup.
    #[link(name = "AVFoundation", kind = "framework")]
    #[allow(unsafe_code)]
    unsafe extern "C" {}

    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVSpeechSynthesisVoice;
    );

    impl AVSpeechSynthesisVoice {
        objc2::extern_methods!(
            #[unsafe(method(speechVoices))]
            #[unsafe(method_family = none)]
            pub fn speechVoices() -> Retained<NSArray<AVSpeechSynthesisVoice>>;

            #[unsafe(method(language))]
            #[unsafe(method_family = none)]
            pub fn language(&self) -> Retained<NSString>;

            #[unsafe(method(name))]
            #[unsafe(method_family = none)]
            pub fn name(&self) -> Retained<NSString>;
        );
    }

    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVSpeechUtterance;
    );

    impl AVSpeechUtterance {
        objc2::extern_methods!(
            #[unsafe(method(speechUtteranceWithString:))]
            #[unsafe(method_family = none)]
            pub fn speechUtteranceWithString(string: &NSString) -> Retained<Self>;

            #[unsafe(method(setRate:))]
            #[unsafe(method_family = none)]
            pub fn setRate(&self, rate: f32);

            #[unsafe(method(setVoice:))]
            #[unsafe(method_family = none)]
            pub fn setVoice(&self, voice: &AVSpeechSynthesisVoice);
        );
    }

    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVSpeechSynthesizer;
    );

    impl AVSpeechSynthesizer {
        objc2::extern_methods!(
            #[unsafe(method(new))]
            #[unsafe(method_family = new)]
            pub fn new() -> Retained<Self>;

            #[unsafe(method(speakUtterance:))]
            #[unsafe(method_family = none)]
            pub fn speakUtterance(&self, utterance: &AVSpeechUtterance);

            #[unsafe(method(stopSpeakingAtBoundary:))]
            #[unsafe(method_family = none)]
            pub fn stopSpeakingAtBoundary(&self, boundary: AVSpeechBoundary) -> bool;

            #[unsafe(method(isSpeaking))]
            #[unsafe(method_family = none)]
            pub fn isSpeaking(&self) -> bool;
        );
    }

    /// Pick the voice with the legacy preference order: Karen/en-AU first,
    /// then any en-AU, then any en, then the first voice listed. Enumerated
    /// once per walker run (AVSpeech objects are not safe to cache in a
    /// static).
    pub fn pick_voice() -> Option<Retained<AVSpeechSynthesisVoice>> {
        let voices = AVSpeechSynthesisVoice::speechVoices();
        let count = voices.count();
        let en_au = NSString::from_str("en-AU");
        let karen = NSString::from_str("Karen");
        let en = NSString::from_str("en");
        let mut first: Option<Retained<AVSpeechSynthesisVoice>> = None;
        let mut au: Option<Retained<AVSpeechSynthesisVoice>> = None;
        let mut any_en: Option<Retained<AVSpeechSynthesisVoice>> = None;
        for idx in 0..count {
            let voice = voices.objectAtIndex(idx);
            if first.is_none() {
                first = Some(voice.clone());
            }
            let language = voice.language();
            if language.isEqualToString(&en_au) {
                if voice.name().isEqualToString(&karen) {
                    return Some(voice);
                }
                if au.is_none() {
                    au = Some(voice.clone());
                }
            } else if language.hasPrefix(&en) && any_en.is_none() {
                any_en = Some(voice.clone());
            }
        }
        au.or(any_en).or(first)
    }
}

#[cfg(target_os = "macos")]
use av::{pick_voice, AVSpeechSynthesizer, AV_SPEECH_BOUNDARY_IMMEDIATE, AVSpeechUtterance};
#[cfg(target_os = "macos")]
use objc2_foundation::NSString;