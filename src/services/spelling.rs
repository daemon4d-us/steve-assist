//! Codes and names that callers spell out ("six v o r j u", "v as in Victor").
//!
//! The recognizer transcribes these faithfully, but the model then tends to
//! "repair" them into something that looks more likely: the digit in
//! "six v o r j u" became the letter S and the reservation was never found.
//! [`annotate`] works the characters out deterministically and appends them
//! to the caller's words, so the model only has to copy them.

/// Fewer characters than this is ordinary speech ("I have a question").
const MIN_RUN: usize = 3;

/// The caller's words as the model should see them: unchanged, plus a note
/// listing every run of spelled-out characters, if there is one.
pub fn annotate(text: &str) -> String {
    let runs = spelled_runs(text);
    if runs.is_empty() {
        return text.to_string();
    }
    format!("{} [spelled out: {}]", text.trim_end(), runs.join(", "))
}

/// Every run of at least [`MIN_RUN`] spelled-out characters, in order.
pub fn spelled_runs(text: &str) -> Vec<String> {
    let tokens: Vec<&str> = text
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|t| !t.is_empty())
        .collect();

    let mut runs = Vec::new();
    let mut run = String::new();
    let mut i = 0;
    while i < tokens.len() {
        match spelled_char(tokens[i]) {
            Some(c) => {
                run.push(c);
                // "v as in Victor": the example word is not part of the code.
                if c.is_ascii_alphabetic() && is_as_in(&tokens[i + 1..]) {
                    i += 3;
                }
            }
            None => flush(&mut run, &mut runs),
        }
        i += 1;
    }
    flush(&mut run, &mut runs);
    runs
}

fn flush(run: &mut String, runs: &mut Vec<String>) {
    // A run of only "a" and "I" is words, not spelling.
    if run.chars().count() >= MIN_RUN && run.chars().any(|c| c != 'A' && c != 'I') {
        runs.push(std::mem::take(run));
    } else {
        run.clear();
    }
}

fn is_as_in(rest: &[&str]) -> bool {
    rest.len() >= 3 && rest[0].eq_ignore_ascii_case("as") && rest[1].eq_ignore_ascii_case("in")
}

/// One spoken character: a single letter, a single digit, or a number word.
fn spelled_char(token: &str) -> Option<char> {
    let mut chars = token.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return c.is_ascii_alphanumeric().then(|| c.to_ascii_uppercase());
    }
    let digit = match token.to_ascii_lowercase().as_str() {
        "zero" => '0',
        "one" => '1',
        "two" => '2',
        "three" => '3',
        "four" => '4',
        "five" => '5',
        "six" => '6',
        "seven" => '7',
        "eight" => '8',
        "nine" => '9',
        _ => return None,
    };
    Some(digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_words_are_digits() {
        assert_eq!(
            annotate("Yeah. Confirmation code is six v o r j u. Last name, Thompson."),
            "Yeah. Confirmation code is six v o r j u. Last name, Thompson. [spelled out: 6VORJU]"
        );
        assert_eq!(
            spelled_runs("It's z k three f f w, and my last name is Rodriguez."),
            ["ZK3FFW"]
        );
    }

    #[test]
    fn phonetic_examples_are_skipped() {
        assert_eq!(
            spelled_runs(
                "Code is six, v as in Victor, o as in Oscar, r as in Romeo, j as in Juliet, \
                 u as in uniform. Last name, Thompson, t h o m p s o n."
            ),
            ["6VORJU", "THOMPSON"]
        );
    }

    #[test]
    fn ordinary_speech_is_left_alone() {
        for text in [
            "I need to change my flight to March twenty fifth.",
            "At most one hundred twenty dollars extra, arriving by four PM.",
            "I have a question about plan B.",
            "Is it a one way ticket?",
            "",
        ] {
            assert_eq!(annotate(text), text, "{text:?}");
        }
    }

    #[test]
    fn digits_and_phone_numbers() {
        assert_eq!(
            spelled_runs("My number is six two six, three nine nine."),
            ["626399"]
        );
        assert_eq!(spelled_runs("Gate B 1 2, seat 4 A"), ["B12"]);
    }
}
