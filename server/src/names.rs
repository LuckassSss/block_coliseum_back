//! Display names: what opponents (and later the ladder) see, never the sign-in login.
//! Every account gets one at register ("Player 123456"); the player can change it once
//! every RENAME_DAYS. The first change away from the given name is free.
//!
//! Rules: 3 to 16 characters after trimming and joining spaces; Latin or Cyrillic letters
//! (not both in one name, so "Pаul" with a Cyrillic а can't pass for "Paul"), digits,
//! spaces, _ and -, at least one letter. Names are unique by `key`: lowercase, Cyrillic
//! lookalikes read as Latin, separators left out, so "COMA", "СОМА" and "c_o_m_a" are one
//! name. Blocked words (blocked_names.txt) are looked for in the name without separators
//! (Latin ones with digits read as letters); a name can't be a bot's ("Stage 3 Bot").

use std::sync::OnceLock;

pub const MIN: usize = 3;
pub const MAX: usize = 16;
pub const RENAME_DAYS: i32 = 30;

pub const RULES: &str = "Name: 3 to 16 letters, digits, spaces, _ or -";

/// The name as it will be kept (trimmed, single spaces), or what's wrong with it.
pub fn clean(raw: &str) -> Result<String, &'static str> {
    let name = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = name.chars().count();
    if !(MIN..=MAX).contains(&count) || !name.chars().all(|c| allowed(c)) {
        return Err(RULES);
    }
    let latin = name.chars().any(|c| c.is_ascii_alphabetic());
    let cyrillic = name.chars().any(is_cyrillic);
    if !latin && !cyrillic {
        return Err("Name needs at least one letter");
    }
    if latin && cyrillic {
        return Err("Use Latin or Cyrillic letters, not both");
    }
    if blocked(&name) {
        return Err("Please choose another name");
    }
    Ok(name)
}

/// What uniqueness is checked on (the players.name_key column).
pub fn key(name: &str) -> String {
    name.chars()
        .filter(|c| !is_separator(*c))
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'а' => 'a',
            'в' => 'b',
            'е' | 'ё' => 'e',
            'к' => 'k',
            'м' => 'm',
            'н' => 'h',
            'о' => 'o',
            'р' => 'p',
            'с' => 'c',
            'т' => 't',
            'у' => 'y',
            'х' => 'x',
            c => c,
        })
        .collect()
}

/// The name a new account gets. Numbers from 100000 up are taken by the accounts that
/// existed before names (migration 0005); a clash is retried with another number.
pub fn generated() -> String {
    format!("Player {}", rand::random::<u32>() % 900_000 + 100_000)
}

fn allowed(c: char) -> bool {
    c.is_ascii_alphanumeric() || is_cyrillic(c) || is_separator(c)
}

fn is_cyrillic(c: char) -> bool {
    matches!(c, 'А'..='я' | 'Ё' | 'ё')
}

fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '_' | '-')
}

fn blocked(name: &str) -> bool {
    // Bots are "Stage N Bot": no player name is a bot's, or ends in one.
    if name.split(is_separator).any(|w| key(w) == "bot") || looks_like_bot(&key(name)) {
        return true;
    }
    // Words are looked for in the lowercase name without separators. In a Latin name
    // digits read as the letters they stand in for ("sh1t", "f4ck"; 1 as i and as l).
    let plain: String = name.chars().filter(|c| !is_separator(*c)).flat_map(char::to_lowercase).collect();
    let read = |one: char| -> String {
        plain
            .chars()
            .map(|c| match c {
                '0' => 'o',
                '1' => one,
                '3' => 'e',
                '4' => 'a',
                '5' => 's',
                '7' => 't',
                c => c,
            })
            .collect()
    };
    let cyrillic: String = plain.chars().map(|c| match c {
        '0' => 'о',
        'ё' => 'е',
        c => c,
    }).collect();
    let (as_i, as_l) = (read('i'), read('l'));
    let (latin_words, cyrillic_words) = blocklist();
    latin_words.iter().any(|w| as_i.contains(w.as_str()) || as_l.contains(w.as_str()))
        || cyrillic_words.iter().any(|w| cyrillic.contains(w.as_str()))
}

/// "stage3bot", "stagebot", "bot": a key that reads as a bot's name.
fn looks_like_bot(k: &str) -> bool {
    let Some(rest) = k.strip_suffix("bot") else { return false };
    rest.is_empty() || rest.trim_end_matches(|c: char| c.is_ascii_digit()).ends_with("stage")
}

/// blocked_names.txt, one word per line, `#` for comments: (Latin words, Cyrillic words),
/// lowercase, ё as е.
fn blocklist() -> &'static (Vec<String>, Vec<String>) {
    static LIST: OnceLock<(Vec<String>, Vec<String>)> = OnceLock::new();
    LIST.get_or_init(|| {
        include_str!("blocked_names.txt")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_lowercase().replace('ё', "е"))
            .partition(|w| w.is_ascii())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_tidied_and_checked() {
        assert_eq!(clean("  Neo   Rider ").as_deref(), Ok("Neo Rider"));
        assert_eq!(clean("Игрок_7").as_deref(), Ok("Игрок_7"));
        assert_eq!(clean("Ёжик-2").as_deref(), Ok("Ёжик-2"));
        assert!(clean("ab").is_err(), "too short");
        assert!(clean(&"a".repeat(17)).is_err(), "too long");
        assert!(clean(&"ж".repeat(16)).is_ok(), "16 characters, 32 bytes");
        assert!(clean("hi!").is_err(), "punctuation");
        assert!(clean("Ωmega").is_err(), "Greek");
        assert!(clean("12345").is_err(), "no letter");
        assert!(clean("___").is_err(), "no letter");
        assert!(clean("Pаul").is_err(), "Cyrillic а in a Latin name");
        assert!(clean("tab\tname").is_ok(), "whitespace becomes one space");
    }

    #[test]
    fn lookalikes_share_a_key() {
        assert_eq!(key("COMA"), key("СОМА")); // the second is Cyrillic
        assert_eq!(key("c_o-m a"), "coma");
        assert_eq!(key("Ёлка"), key("елка"));
        assert_eq!(key("Player 100001"), "player100001", "the key migration 0005 writes");
        assert_ne!(key("Paul"), key("Pavel"));
    }

    #[test]
    fn bad_and_bot_names_are_blocked() {
        for bad in ["Stage 3 Bot", "stage_10_bot", "StageBot", "Bot", "the bot", "Admin", "xx_admin", "Fuck", "f_u_c_k",
            "sh1t head", "Сука", "С_У_К_А", "cyka", "Discopok", "хуЁвый"]
        {
            assert!(clean(bad).is_err(), "{bad} should be blocked");
        }
        for ok in ["Robotnik", "Bottle", "Abbott", "Stage Fright", "Classic", "Grass", "Shiitake", "Debate", "Tsukasa", "Fukuoka", "Nazir", "Скорпион", "Мудрец"] {
            assert!(clean(ok).is_ok(), "{ok} should be fine");
        }
    }

    #[test]
    fn generated_names_follow_the_rules() {
        for _ in 0..100 {
            let n = generated();
            assert_eq!(clean(&n).as_deref(), Ok(n.as_str()));
            assert_eq!(n.len(), "Player 123456".len());
        }
    }
}
