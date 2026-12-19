//! Turn-taking rules: what counts as an interruption, and what the caller
//! actually heard of a reply that was cut off.
//!
//! - **Barge-in.** When the caller starts speaking while Steve's audio is
//!   playing, Steve stops: it flushes the audio queued at Twilio (`clear`) and
//!   rewrites its last message in the history to the part that was heard, so
//!   the model knows where it was cut off.
//! - **Backchannels are not interruptions.** "uh-huh", "yeah", "okay" said
//!   over Steve's speech signal listening, not a wish to talk; Steve keeps
//!   going, and if that is all the caller said, it is not answered either. If
//!   the words grow into a real sentence ("yeah but actually..."), it is an
//!   interruption after all.
//! - **What was heard.** Steve sends a reply's audio in one burst followed by
//!   a Twilio `mark`; Twilio echoes the mark when playback reaches it. Until
//!   then, how much was heard is estimated from the time since playback
//!   started, at 8000 mu-law bytes per second.

use std::time::{Duration, Instant};

use crate::services::speech::SpeechEvent;

/// Allowance for network and jitter-buffer delay when a client does not echo
/// marks and playback has to be judged by time alone.
const PLAYOUT_GRACE: Duration = Duration::from_millis(400);

/// Words a listener says to show they are following, not to take the floor.
const BACKCHANNEL_WORDS: &[&str] = &[
    "uh", "huh", "uh-huh", "uhhuh", "mhm", "mm", "mmm", "mm-hmm", "mmhmm", "hmm", "hm", "yeah",
    "yep", "yup", "yes", "ok", "okay", "right", "sure", "alright", "got", "it", "i", "see", "cool",
    "great", "nice", "oh", "ah", "wow", "true", "exactly", "perfect", "gotcha",
];

/// Whether `text` is only a backchannel ("uh-huh", "okay", "got it", "yeah
/// right"). At most three words, all from the backchannel list. Words that
/// ask Steve to stop ("wait", "no", "hold on") are never backchannels.
pub fn is_backchannel(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    !words.is_empty()
        && words.len() <= 3
        && words
            .iter()
            .all(|w| BACKCHANNEL_WORDS.contains(&w.as_str()))
}

/// One reply's audio as it plays out at the caller's end.
#[derive(Debug, Clone)]
pub struct Playback {
    pub text: String,
    pub mark: String,
    pub started: Instant,
    pub duration: Duration,
    /// The client echoed the mark: everything has been played.
    pub done: bool,
}

impl Playback {
    pub fn new(text: String, mark: String, audio_bytes: usize, started: Instant) -> Self {
        Self {
            text,
            mark,
            started,
            duration: Duration::from_millis((audio_bytes as u64) / 8),
            done: false,
        }
    }

    /// Whether the caller is still hearing this reply at `now`. Without a mark
    /// echo, judged by time.
    pub fn is_playing(&self, now: Instant) -> bool {
        !self.done && now < self.started + self.duration + PLAYOUT_GRACE
    }

    /// The part of the reply the caller had heard by `now`.
    pub fn heard_text(&self, now: Instant) -> String {
        if self.done || self.duration.is_zero() {
            return self.text.clone();
        }
        let fraction =
            now.saturating_duration_since(self.started).as_secs_f64() / self.duration.as_secs_f64();
        truncate_to_fraction(&self.text, fraction)
    }
}

/// The first `fraction` of `text`, cut back to a word boundary. Characters
/// are a fair proxy for speaking time.
pub fn truncate_to_fraction(text: &str, fraction: f64) -> String {
    if fraction >= 1.0 {
        return text.to_string();
    }
    if fraction <= 0.0 {
        return String::new();
    }
    let target = (text.chars().count() as f64 * fraction).round() as usize;
    let mut end = 0;
    for (i, (byte, c)) in text.char_indices().enumerate() {
        if i >= target {
            break;
        }
        if c.is_whitespace() {
            end = byte;
        }
    }
    text[..end]
        .trim_end_matches(|c: char| c == ',' || c.is_whitespace())
        .to_string()
}

/// How Steve's history records a reply the caller cut off.
pub fn interrupted_reply(heard: &str) -> String {
    if heard.is_empty() {
        "[interrupted by the caller before saying anything]".to_string()
    } else {
        format!("{heard}... [interrupted by the caller]")
    }
}

/// What the caller has done in their current turn.
#[derive(Debug, Default, Clone)]
pub struct CallerTurn {
    /// StartOfTurn was seen (Flux); Nova and Google only report the end.
    pub seen_start: bool,
    /// The turn began while Steve's audio was playing.
    pub over_speech: bool,
    /// Only backchannel words so far, said over Steve: not yet an interruption.
    pub backchannel_pending: bool,
    /// This turn interrupted Steve.
    pub interrupted: bool,
}

/// What the turn manager should do about one speech event.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Decision {
    /// Stop Steve's audio now (barge-in).
    pub interrupt: bool,
    /// The caller finished a turn that needs an answer.
    pub answer: bool,
    /// The caller finished a turn that was only a backchannel over Steve's
    /// speech: not answered.
    pub ignored_backchannel: bool,
}

/// The turn-taking rules as a pure function of the caller's turn so far, the
/// new speech event, and whether Steve's audio is playing.
pub fn decide(caller: &mut CallerTurn, event: &SpeechEvent, steve_playing: bool) -> Decision {
    let mut d = Decision::default();
    match event {
        SpeechEvent::TurnStarted(words) => {
            *caller = CallerTurn {
                seen_start: true,
                over_speech: steve_playing,
                ..Default::default()
            };
            if steve_playing {
                if words.is_empty() || is_backchannel(words) {
                    caller.backchannel_pending = true;
                } else {
                    caller.interrupted = true;
                    d.interrupt = true;
                }
            }
        }
        SpeechEvent::Partial(words) => {
            if caller.backchannel_pending && !is_backchannel(words) {
                caller.backchannel_pending = false;
                if steve_playing {
                    caller.interrupted = true;
                    d.interrupt = true;
                }
            }
        }
        SpeechEvent::TurnEnded(words) => {
            let mut turn = std::mem::take(caller);
            if !turn.seen_start && steve_playing {
                // Recognizers without turn events: decide at the end.
                turn.over_speech = true;
                if !is_backchannel(words) {
                    turn.interrupted = true;
                    d.interrupt = true;
                }
            }
            if turn.over_speech && !turn.interrupted && is_backchannel(words) {
                d.ignored_backchannel = true;
            } else {
                d.answer = true;
            }
        }
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(events: &[(SpeechEvent, bool)]) -> Vec<Decision> {
        let mut caller = CallerTurn::default();
        events
            .iter()
            .map(|(e, playing)| decide(&mut caller, e, *playing))
            .collect()
    }
    fn started(t: &str) -> SpeechEvent {
        SpeechEvent::TurnStarted(t.into())
    }
    fn partial(t: &str) -> SpeechEvent {
        SpeechEvent::Partial(t.into())
    }
    fn ended(t: &str) -> SpeechEvent {
        SpeechEvent::TurnEnded(t.into())
    }
    const INTERRUPT: Decision = Decision {
        interrupt: true,
        answer: false,
        ignored_backchannel: false,
    };
    const NOTHING: Decision = Decision {
        interrupt: false,
        answer: false,
        ignored_backchannel: false,
    };
    const ANSWER: Decision = Decision {
        interrupt: false,
        answer: true,
        ignored_backchannel: false,
    };
    const IGNORED: Decision = Decision {
        interrupt: false,
        answer: false,
        ignored_backchannel: true,
    };

    #[test]
    fn speaking_over_steve_interrupts_at_once() {
        let d = run(&[
            (started("Wait"), true),
            (partial("Wait that's not"), false),
            (ended("Wait, that's not my date."), false),
        ]);
        assert_eq!(d, vec![INTERRUPT, NOTHING, ANSWER]);
    }

    #[test]
    fn a_backchannel_over_steve_neither_interrupts_nor_gets_an_answer() {
        let d = run(&[
            (started("uh-huh"), true),
            (partial("uh-huh"), true),
            (ended("Uh-huh."), true),
        ]);
        assert_eq!(d, vec![NOTHING, NOTHING, IGNORED]);
    }

    #[test]
    fn a_backchannel_that_grows_into_a_sentence_interrupts() {
        let d = run(&[
            (started("yeah"), true),
            (partial("yeah but actually"), true),
            (ended("Yeah but actually make it Friday."), false),
        ]);
        assert_eq!(d, vec![NOTHING, INTERRUPT, ANSWER]);
    }

    #[test]
    fn a_backchannel_after_steve_finished_is_a_real_answer() {
        // "Okay" in reply to a question is an answer, not a backchannel.
        let d = run(&[(started("okay"), false), (ended("Okay."), false)]);
        assert_eq!(d, vec![NOTHING, ANSWER]);
    }

    #[test]
    fn nova_style_recognizers_decide_at_the_end() {
        let d = run(&[(ended("No, the other one."), true)]);
        assert_eq!(
            d,
            vec![Decision {
                interrupt: true,
                answer: true,
                ignored_backchannel: false
            }]
        );
        let d = run(&[(ended("Mm-hmm."), true)]);
        assert_eq!(d, vec![IGNORED]);
        let d = run(&[(ended("Book it please."), false)]);
        assert_eq!(d, vec![ANSWER]);
    }

    #[test]
    fn each_turn_starts_fresh() {
        let d = run(&[
            (started("uh-huh"), true),
            (ended("uh-huh"), true),
            (started("Hello"), false),
            (ended("Hello?"), false),
        ]);
        assert_eq!(d, vec![NOTHING, IGNORED, NOTHING, ANSWER]);
    }

    #[test]
    fn backchannels_are_recognized() {
        for t in [
            "uh-huh",
            "Okay.",
            "yeah",
            "Mm-hmm",
            "got it",
            "Yeah, right.",
            "I see",
            "OK okay",
        ] {
            assert!(is_backchannel(t), "{t}");
        }
    }

    #[test]
    fn real_interruptions_are_not_backchannels() {
        for t in [
            "wait",
            "No, that's wrong",
            "hold on",
            "yeah but actually I meant Tuesday",
            "Okay, can you change it to Friday?",
            "",
            "stop",
        ] {
            assert!(!is_backchannel(t), "{t}");
        }
    }

    #[test]
    fn heard_text_follows_playback_time() {
        let t0 = Instant::now();
        // 2 seconds of audio
        let p = Playback::new(
            "Your appointment is on Tuesday at three with Doctor Lee.".into(),
            "reply-1".into(),
            16_000,
            t0,
        );
        assert!(p.is_playing(t0 + Duration::from_millis(500)));
        assert!(!p.is_playing(t0 + Duration::from_millis(2500)));
        let half = p.heard_text(t0 + Duration::from_secs(1));
        // Halfway lands inside "Tuesday": only whole words count as heard.
        assert_eq!(half, "Your appointment is on");
        assert_eq!(p.heard_text(t0), "");
        assert_eq!(p.heard_text(t0 + Duration::from_secs(5)), p.text);
    }

    #[test]
    fn a_mark_echo_ends_playback() {
        let t0 = Instant::now();
        let mut p = Playback::new("Hello there.".into(), "reply-1".into(), 8_000, t0);
        p.done = true;
        assert!(!p.is_playing(t0));
        assert_eq!(p.heard_text(t0), "Hello there.");
    }

    #[test]
    fn truncation_cuts_at_word_boundaries() {
        assert_eq!(truncate_to_fraction("one two three four", 0.5), "one two");
        assert_eq!(truncate_to_fraction("one, two three", 0.35), "one");
        assert_eq!(truncate_to_fraction("one two", 1.0), "one two");
        assert_eq!(
            truncate_to_fraction("Привет мир как дела", 0.6),
            "Привет мир"
        );
    }

    #[test]
    fn interrupted_replies_say_so() {
        assert_eq!(
            interrupted_reply("Your appointment is"),
            "Your appointment is... [interrupted by the caller]"
        );
        assert!(interrupted_reply("").contains("before saying anything"));
    }
}
