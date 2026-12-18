//! The TTS worker: reads reply text aloud through the macOS native speech
//! engine in sentence-sized chunks, mirroring the legacy Web Speech add-on:
//! chunks are read one after another so sentences get natural pauses, the
//! voice is picked with the legacy preference order (Karen/en-AU first), and
//! a live speed change cancels the in-flight chunk and resumes it at the new
//! rate instead of restarting the whole message. Audio is rendered through an
//! AVAudioEngine graph (player -> time pitch -> main mixer): the
//! AVSpeechSynthesizer only generates buffers (normal rate 0.5) via
//! `writeUtterance:toBufferCallback:`, and playback speed will live in the
//! time-pitch unit.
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
/// only thread that touches the AVSpeech/AVAudio objects. The synthesizer
/// generates buffers at `SPEED * 0.5` which the callback schedules on the
/// player node (player -> main mixer; TimePitch attached but unused); a
/// zero-length buffer ends an utterance. Stops when a newer `Speak`
/// supersedes this ticket; resumes the current chunk at the new speed when
/// a live speed change lands mid-chunk; pushes `Done` when all chunks are
/// read.
#[cfg(target_os = "macos")]
fn walk(chunks: Vec<String>, ticket: u64) {
    use block2::RcBlock;

    let synthesizer = AVSpeechSynthesizer::new();
    let engine = AVAudioEngine::new();
    let player = AVAudioPlayerNode::new();
    let time_pitch = AVAudioUnitTimePitch::new();
    engine.attachNode(&player);
    engine.attachNode(&time_pitch);
    let main_mixer = engine.mainMixerNode();

    let voice = pick_voice();
    // The graph is wired once, on the first synthesised buffer, using that
    // buffer's format; later chunks reuse it.
    let ready = AtomicBool::new(false);
    let mut idx = 0;
    while idx < chunks.len() {
        if GENERATION.load(Ordering::Acquire) != ticket {
            teardown(&synthesizer, &engine, &player);
            RUNNING.store(false, Ordering::Release);
            return;
        }
        if RESUMED.swap(false, Ordering::AcqRel) {
            stop_speaking(&synthesizer);
            player.stop();
            // Restart rendering so the next chunk plays.
            player.play();
        }
        let text = NSString::from_str(&chunks[idx]);
        let utterance = AVSpeechUtterance::speechUtteranceWithString(&text);
        // The synthesiser's normal rate is 0.5, so the live `SPEED`
        // multiplier (1.0 normal, 2.0 fast) scales it; a mid-chunk change
        // resumes this chunk at the new rate via the RESUMED branch.
        let speed = f32::from_bits(SPEED.load(Ordering::Acquire));
        utterance.setRate(speed * 0.5);
        if let Some(voice) = &voice {
            utterance.setVoice(voice);
        }
        // The callback runs on the synthesizer's thread: schedule non-zero
        // buffers on the player; a zero-length buffer ends the utterance.
        let end = AtomicBool::new(false);
        // Playback-drain counters: `scheduled`/`frames` count what went to
        // the player, `completed` counts handler fires.
        let scheduled = AtomicU64::new(0);
        let completed = AtomicU64::new(0);
        let frames = AtomicU64::new(0);
        // `AVAudioNodeCompletionHandler` is `void (^)(void)`.
        let handler = RcBlock::new(|| {
            completed.fetch_add(1, Ordering::Release);
        });
        let callback = RcBlock::new(|buffer: &AVAudioBuffer| {
            if !ready.swap(true, Ordering::AcqRel) {
                // Wire the graph around the synthesiser's own buffer format
                // (the voice's audio-file settings) so scheduleBuffer's
                // format checks pass, then start rendering.
                let fmt = buffer.format();
                // DIAGNOSTIC BISECT: player -> mainMixer directly, skipping
                // the TimePitch unit; log both endpoint formats.
                let out_fmt = engine.outputNode().outputFormatForBus(0);
                eprintln!(
                    "[tts-diag] outputNode fmt: sr={} ch={}",
                    out_fmt.sampleRate(),
                    out_fmt.channelCount()
                );
                let mix_fmt = main_mixer.outputFormatForBus(0);
                eprintln!(
                    "[tts-diag] mainMixer fmt: sr={} ch={}",
                    mix_fmt.sampleRate(),
                    mix_fmt.channelCount()
                );
                engine.connect(&player, &main_mixer, Some(&fmt));
                engine.prepare();
                let mut err_obj: *mut core::ffi::c_void = core::ptr::null_mut();
                let started = engine.startAndReturnError(OutError(
                    core::ptr::addr_of_mut!(err_obj).cast::<core::ffi::c_void>(),
                ));
                if !started && !err_obj.is_null() {
                    let err: &NSError = unsafe { &*(err_obj as *const NSError) };
                    eprintln!(
                        "[tts-diag] start failed: domain={} code={} desc={}",
                        err.domain(),
                        err.code(),
                        err.localizedDescription()
                    );
                }
                player.play();
                eprintln!(
                    "[tts-diag] graph up: sr={} ch={} common={} interleaved={} frames={} started={} running={} player={}",
                    fmt.sampleRate(),
                    fmt.channelCount(),
                    fmt.commonFormat(),
                    fmt.isInterleaved(),
                    buffer.frameLength(),
                    started,
                    engine.isRunning(),
                    player.isPlaying()
                );
            }
            if buffer.frameLength() == 0 {
                eprintln!(
                    "[tts-diag] end: scheduled={} completed={} frames={}",
                    scheduled.load(Ordering::Acquire),
                    completed.load(Ordering::Acquire),
                    frames.load(Ordering::Acquire)
                );
                end.store(true, Ordering::Release);
            } else {
                scheduled.fetch_add(1, Ordering::Release);
                frames.fetch_add(u64::from(buffer.frameLength()), Ordering::Release);
                player.scheduleBuffer(
                    buffer,
                    Some(BlockPtr(core::ptr::NonNull::from(&*handler).cast())),
                );
            }
        });
        synthesizer.writeUtterance(
            &utterance,
            BlockPtr(core::ptr::NonNull::from(&*callback).cast()),
        );
        let mut resumed = false;
        while !end.load(Ordering::Acquire) {
            if GENERATION.load(Ordering::Acquire) != ticket {
                teardown(&synthesizer, &engine, &player);
                RUNNING.store(false, Ordering::Release);
                return;
            }
            if RESUMED.swap(false, Ordering::AcqRel) {
                stop_speaking(&synthesizer);
                player.stop();
                // `stop` clears the queue and freezes sample time; restart
                // rendering so the re-synthesised chunk plays.
                player.play();
                resumed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // Playback drain: do not advance or tear down until every scheduled
        // buffer's completion handler has fired; Stop stays immediate via
        // the GENERATION/RESUMED checks.
        while completed.load(Ordering::Acquire) < scheduled.load(Ordering::Acquire) {
            if GENERATION.load(Ordering::Acquire) != ticket {
                teardown(&synthesizer, &engine, &player);
                RUNNING.store(false, Ordering::Release);
                return;
            }
            if RESUMED.swap(false, Ordering::AcqRel) {
                stop_speaking(&synthesizer);
                player.stop();
                player.play();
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
    teardown(&synthesizer, &engine, &player);
    RUNNING.store(false, Ordering::Release);
    push(Event::Done);
}

/// Halt generation, stop playback and stop the engine so the node refs can
/// drop cleanly.
#[cfg(target_os = "macos")]
fn teardown(
    synthesizer: &AVSpeechSynthesizer,
    engine: &AVAudioEngine,
    player: &AVAudioPlayerNode,
) {
    stop_speaking(synthesizer);
    player.stop();
    engine.stop();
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

    // Link the frameworks so their Objective-C classes are registered at startup.
    #[link(name = "AVFoundation", kind = "framework")]
    #[link(name = "AVFAudio", kind = "framework")]
    #[allow(unsafe_code)]
    unsafe extern "C" {}


    /// Stand-in for an `NSError **` out parameter; we pass NULL and
    /// ignore the error.
    /// SAFETY: transparent over a C pointer, encoded as a pointer to an object.
    #[repr(transparent)]
    #[derive(PartialEq, Eq, Hash)]
    pub struct OutError(pub *mut core::ffi::c_void);

    // SAFETY: `OutError` is a C pointer; `NSError **` encodes as `^@`.
    unsafe impl objc2::encode::Encode for OutError {
        const ENCODING: objc2::encode::Encoding =
            objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Object);
    }

    /// Stand-in for an ObjC block pointer: the `RcBlock`'s pointer is
    /// passed directly, encoded as `#` (Block). This avoids the
    /// `BlockFn`/HRTB bound on `&Block<dyn Fn(&AVAudioBuffer)>`.
    /// SAFETY: transparent over a C pointer; the `RcBlock` stays alive
    /// for the duration of the callbacks.
    #[repr(transparent)]
    #[derive(PartialEq, Eq, Hash)]
    pub struct BlockPtr(pub core::ptr::NonNull<core::ffi::c_void>);

    // SAFETY: `BlockPtr` is an ObjC block pointer; blocks encode as `#`.
    unsafe impl objc2::encode::Encode for BlockPtr {
        const ENCODING: objc2::encode::Encoding = objc2::encode::Encoding::Block;
    }

    // SAFETY: `BlockPtr` is `repr(transparent)` over `NonNull`, so
    // `Option<BlockPtr>` has the same layout; `None` passes a null block
    // (used for the nullable `completionHandler:` argument).
    unsafe impl objc2::encode::OptionEncode for BlockPtr {}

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

    // AVAudioBuffer: the synthesized speech buffer handed to the
    // writeUtterance callback; `frameLength` 0 signals the end of an
    // utterance.
    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioBuffer;
    );

    impl AVAudioBuffer {
        objc2::extern_methods!(
            #[unsafe(method(frameLength))]
            #[unsafe(method_family = none)]
            pub fn frameLength(&self) -> u32;

            #[unsafe(method(format))]
            #[unsafe(method_family = none)]
            pub fn format(&self) -> Retained<AVAudioFormat>;
        );
    }

    // AVAudioFormat: only needed as the (nullable) format argument of
    // connect:to:format:.
    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioFormat;
    );

    impl AVAudioFormat {
        objc2::extern_methods!(
            #[unsafe(method(sampleRate))]
            #[unsafe(method_family = none)]
            pub fn sampleRate(&self) -> f64;

            // NS_ENUM(NSUInteger) -> encodes as 'Q' (unsigned long).
            #[unsafe(method(commonFormat))]
            #[unsafe(method_family = none)]
            pub fn commonFormat(&self) -> u64;

            #[unsafe(method(isInterleaved))]
            #[unsafe(method_family = none)]
            pub fn isInterleaved(&self) -> bool;

            #[unsafe(method(channelCount))]
            #[unsafe(method_family = none)]
            pub fn channelCount(&self) -> u32;
        );
    }

    // AVAudioNode: base class of the engine nodes.
    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioNode;
    );

    impl AVAudioNode {
        objc2::extern_methods!(
            // AVAudioNodeBus is NS_ENUM(NSUInteger) -> encodes as 'Q'.
            #[unsafe(method(outputFormatForBus:))]
            #[unsafe(method_family = none)]
            pub fn outputFormatForBus(&self, bus: u64) -> Retained<AVAudioFormat>;
        );
    }

    // AVAudioMixerNode: the engine's main mixer is the graph output.
    objc2::extern_class!(
        #[unsafe(super(AVAudioNode))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioMixerNode;
    );

    // AVAudioUnitTimePitch: time-stretch/pitch unit between the player and
    // the mixer; `rate` stays 1.0 this checkpoint (speed wiring lands later).
    objc2::extern_class!(
        #[unsafe(super(AVAudioNode))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioUnitTimePitch;
    );

    impl AVAudioUnitTimePitch {
        objc2::extern_methods!(
            #[unsafe(method(new))]
            #[unsafe(method_family = new)]
            pub fn new() -> Retained<Self>;

            #[unsafe(method(setRate:))]
            #[unsafe(method_family = none)]
            pub fn setRate(&self, rate: f32);
        );
    }

    // AVAudioPlayerNode: plays the synthesized buffers scheduled by the
    // writeUtterance callback.
    objc2::extern_class!(
        #[unsafe(super(AVAudioNode))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioPlayerNode;
    );

    impl AVAudioPlayerNode {
        objc2::extern_methods!(
            #[unsafe(method(new))]
            #[unsafe(method_family = new)]
            pub fn new() -> Retained<Self>;

            // `completionHandler:` is a nullable block; pass `None` (NULL).
            #[unsafe(method(scheduleBuffer:completionHandler:))]
            #[unsafe(method_family = none)]
            pub fn scheduleBuffer(&self, buffer: &AVAudioBuffer, handler: Option<BlockPtr>);

            #[unsafe(method(play))]
            #[unsafe(method_family = none)]
            pub fn play(&self);

            #[unsafe(method(stop))]
            #[unsafe(method_family = none)]
            pub fn stop(&self);

            #[unsafe(method(isPlaying))]
            #[unsafe(method_family = none)]
            pub fn isPlaying(&self) -> bool;
        );
    }

    // AVAudioEngine: the graph host (player -> time pitch -> main mixer).
    objc2::extern_class!(
        #[unsafe(super(NSObject))]
        #[derive(PartialEq, Eq, Hash)]
        pub struct AVAudioEngine;
    );

    impl AVAudioEngine {
        objc2::extern_methods!(
            #[unsafe(method(new))]
            #[unsafe(method_family = new)]
            pub fn new() -> Retained<Self>;

            #[unsafe(method(attachNode:))]
            #[unsafe(method_family = none)]
            pub fn attachNode(&self, node: &AVAudioNode);

            #[unsafe(method(connect:to:format:))]
            #[unsafe(method_family = none)]
            pub fn connect(
                &self,
                node: &AVAudioNode,
                mixer: &AVAudioNode,
                format: Option<&AVAudioFormat>,
            );

            #[unsafe(method(prepare))]
            #[unsafe(method_family = none)]
            pub fn prepare(&self);

            #[unsafe(method(startAndReturnError:))]
            #[unsafe(method_family = none)]
            pub fn startAndReturnError(&self, outError: OutError) -> bool;

            #[unsafe(method(isRunning))]
            #[unsafe(method_family = none)]
            pub fn isRunning(&self) -> bool;

            #[unsafe(method(stop))]
            #[unsafe(method_family = none)]
            pub fn stop(&self);

            #[unsafe(method(mainMixerNode))]
            #[unsafe(method_family = none)]
            pub fn mainMixerNode(&self) -> Retained<AVAudioMixerNode>;

            #[unsafe(method(outputNode))]
            #[unsafe(method_family = none)]
            pub fn outputNode(&self) -> Retained<AVAudioNode>;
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

            // Synthesis-only generation: buffers are handed to `callback`
            // (zero-length buffer = end of utterance) instead of being
            // played by the synthesizer.
            #[unsafe(method(writeUtterance:toBufferCallback:))]
            #[unsafe(method_family = none)]
            pub fn writeUtterance(
                &self,
                utterance: &AVSpeechUtterance,
                callback: BlockPtr,
            );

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
use av::{
    pick_voice, AVAudioBuffer, AVAudioEngine, AVAudioPlayerNode, AVAudioUnitTimePitch,
    AVSpeechSynthesizer, AV_SPEECH_BOUNDARY_IMMEDIATE, AVSpeechUtterance, BlockPtr,
    OutError,
};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSError, NSString};