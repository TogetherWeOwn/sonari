use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

static FEATURED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^| )(?:feat|featuring|ft) ").expect("constant regex is valid")
});
static BRACKETED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\s*(?:\(([^()]*)\)|\[([^\[\]]*)\])$").expect("constant regex is valid")
});
static DASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+[-‐‑‒–—−]\s+").expect("constant regex is valid"));
static ARTIST_JOIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r",\s+|\s+[+/×xX]\s+").expect("constant regex is valid"));
static EDITION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:(?:\d{4} |digitally )*remaster(?:ed)?(?: in)?(?: \d{4})?(?: version)?|",
        r"(?:(?:\d+(?:st|nd|rd|th) )?anniversary|(?:\d{4} )?deluxe|expanded|special|standard|album|original|studio)",
        r"(?: (?:edition|version|remaster(?:ed)?))?|original mix)$"
    )).expect("constant regex is valid")
});

/// Canonical text shared by retrieval, ranking and the response cache.
fn fold(text: &str) -> String {
    let mut result = String::new();
    let mut separator = false;
    let mut keep_mark = false;
    for character in text.to_lowercase().nfkd() {
        if matches!(character, '\'' | '’' | 'ʼ') {
            continue;
        }
        if is_combining_mark(character) {
            // Strip marks from decomposed Latin letters. Keep marks that form part of
            // non-Latin words, such as Japanese dakuten and Indic vowel signs.
            if keep_mark {
                result.push(character);
            }
            continue;
        }
        keep_mark = false;
        if !character.is_alphanumeric() && character != '&' {
            separator = true;
            continue;
        }
        if (separator || character == '&') && !result.is_empty() {
            result.push(' ');
        }
        if character == '&' {
            result.push_str("and");
            separator = true;
        } else {
            match character {
                'ø' => result.push('o'),
                'ł' => result.push('l'),
                'đ' => result.push('d'),
                'æ' => result.push_str("ae"),
                'œ' => result.push_str("oe"),
                'ß' => result.push_str("ss"),
                _ => result.push(character),
            }
            keep_mark = result.ends_with(|last: char| !last.is_ascii());
            separator = false;
        }
    }
    // Catalog names can consist entirely of punctuation (for example, "!!!").
    if result.is_empty() {
        return text.trim().to_lowercase();
    }
    result.nfc().collect()
}

fn without_feature(text: &str) -> &str {
    FEATURED
        .find(text)
        .filter(|found| found.start() > 0)
        .map_or(text, |found| &text[..found.start()])
}

fn main_credit(text: &str) -> &str {
    let featured = without_feature(text);
    featured
        .split_once(" with ")
        .map_or(featured, |(main, _)| main)
}

#[derive(PartialEq, Eq)]
struct Recording {
    kind: &'static str,
    label: String,
}

impl Recording {
    fn parse(tag: &str) -> Option<Self> {
        let kind = match tag {
            "live" | "live version" | "live recording" => "live",
            "acoustic" | "acoustic version" | "unplugged" => "acoustic",
            "instrumental" | "instrumental version" => "instrumental",
            "demo" | "demo version" => "demo",
            "cover" | "cover version" => "cover",
            "karaoke" | "karaoke version" => "karaoke",
            _ if tag.starts_with("karaoke ") || tag.ends_with(" karaoke") => "karaoke",
            _ if tag.contains("originally performed by ") => "cover",
            _ if ["live at ", "live from ", "live in ", "live on "]
                .iter()
                .any(|prefix| tag.starts_with(prefix)) =>
            {
                "live"
            }
            "edit" | "radio edit" | "single edit" => "edit",
            _ if tag.ends_with(" edit") => "edit",
            "mix" | "remix" => "remix",
            _ if tag.ends_with(" remix")
                || tag.ends_with(" mix")
                || tag.starts_with("remix by ") =>
            {
                "remix"
            }
            _ if tag.ends_with(" version") => "version",
            _ => return None,
        };
        let label = match tag {
            "live version"
            | "live recording"
            | "acoustic version"
            | "unplugged"
            | "instrumental version"
            | "demo version"
            | "cover version"
            | "mix" => kind,
            _ => tag,
        };
        Some(Self {
            kind,
            label: label.to_owned(),
        })
    }

    fn points(&self, candidate: &Self) -> (u8, &'static str) {
        if self == candidate || (self.kind == candidate.kind && self.label == self.kind) {
            (15, "recording version matches")
        } else if self.kind == candidate.kind && candidate.label == candidate.kind {
            (7, "recording version partly matches")
        } else {
            (0, "recording version differs")
        }
    }
}

struct Title {
    base: String,
    recording: Option<Recording>,
    explicit: Option<bool>,
    subtitle: Option<String>,
}

impl Title {
    fn parse(title: &str, version: Option<&str>) -> Self {
        let mut result = Self {
            base: String::new(),
            recording: None,
            explicit: None,
            subtitle: None,
        };
        let mut remaining = title.trim();
        while let Some((base, suffix)) = suffix(remaining) {
            if base.trim().is_empty() || !result.apply_tag(&fold(suffix)) {
                break;
            }
            remaining = base.trim_end();
        }
        if let Some(version) = version {
            for tag in DASH.split(version) {
                let tag = fold(tag);
                if !tag.is_empty() && !result.apply_tag(&tag) {
                    result.subtitle.get_or_insert(tag);
                }
            }
        }
        result.base = without_feature(&fold(remaining)).to_owned();
        result
    }

    fn apply_tag(&mut self, tag: &str) -> bool {
        let tag = without_feature(tag);
        match tag {
            "clean" | "clean version" | "clean edit" | "censored" => {
                self.explicit.get_or_insert(false);
            }
            "explicit" | "explicit version" | "uncensored" => {
                self.explicit.get_or_insert(true);
            }
            _ if FEATURED.is_match(tag) || EDITION.is_match(tag) => (),
            _ => {
                let Some(recording) = Recording::parse(tag) else {
                    return false;
                };
                self.recording.get_or_insert(recording);
            }
        }
        true
    }
}

fn suffix(title: &str) -> Option<(&str, &str)> {
    if let Some(captures) = BRACKETED.captures(title) {
        let start = captures.get(0)?.start();
        return Some((
            &title[..start],
            captures.get(1).or_else(|| captures.get(2))?.as_str(),
        ));
    }
    let dash = DASH.find_iter(title).last()?;
    Some((&title[..dash.start()], &title[dash.end()..]))
}

pub struct Credit {
    artist: String,
    title: Title,
}

impl Credit {
    pub fn new(artist: &str, title: &str) -> Self {
        Self {
            artist: without_feature(&fold(artist)).to_owned(),
            title: Title::parse(title, None),
        }
    }

    pub fn artist(&self) -> &str {
        &self.artist
    }

    pub fn title(&self) -> &str {
        &self.title.base
    }

    pub fn version(&self) -> Option<&str> {
        self.title
            .recording
            .as_ref()
            .map(|recording| recording.label.as_str())
    }

    pub fn explicit(&self) -> Option<bool> {
        self.title.explicit
    }

    pub fn search_term(&self) -> String {
        format!("{} {}", self.artist(), self.title())
    }

    pub fn fallback_term(&self) -> String {
        if let Some(version) = self.version() {
            return format!("{} {} {version}", self.artist(), self.title());
        }
        if main_credit(&self.artist) != self.artist() {
            return format!("{} {}", main_credit(self.artist()), self.title());
        }
        if let Some((title, _)) = self.title().split_once(" with ") {
            return format!("{} {title}", self.artist());
        }
        self.title().to_owned()
    }

    fn artist_points(&self, item: &Value) -> (u8, &'static str) {
        let points = artist_names(item)
            .map(|(raw_name, role)| {
                let name = fold(raw_name);
                if name == self.artist && role != "featured" {
                    25
                } else if !name.is_empty()
                    && (main_credit(&name) == main_credit(&self.artist)
                        || name
                            .split_once(" and ")
                            .is_some_and(|(main, _)| main == self.artist)
                        || ARTIST_JOIN
                            .find(raw_name)
                            .is_some_and(|join| fold(&raw_name[..join.start()]) == self.artist))
                {
                    15
                } else {
                    0
                }
            })
            .max()
            .unwrap_or(0);
        let reason = match points {
            25 => "artist matches",
            15 => "artist appears in credits",
            _ => "artist differs",
        };
        (points, reason)
    }

    fn title_matches(&self, title: &Title, item: &Value) -> bool {
        let query = self.title();
        if query == title.base {
            return true;
        }
        if title.subtitle.as_ref().is_some_and(|subtitle| {
            query
                .strip_prefix(title.base.as_str())
                .and_then(|suffix| suffix.strip_prefix(' '))
                == Some(subtitle.as_str())
        }) {
            return true;
        }
        // A trailing "with ..." may be a guest credit or part of the song name.
        // Compare both forms when the catalog credits corroborate the guest.
        let with_guest = |full: &str, base: &str| {
            full.strip_prefix(base)
                .and_then(|suffix| suffix.strip_prefix(" with "))
                .is_some_and(|guest| artist_names(item).any(|(name, _)| fold(name) == guest))
        };
        with_guest(query, &title.base) || with_guest(&title.base, query)
    }

    pub(super) fn score(&self, item: &Value) -> (u8, Vec<&'static str>, Option<bool>) {
        let title = item_title(item);
        let (artist_points, artist_reason) = self.artist_points(item);
        let mut reasons = vec!["title differs", artist_reason];
        let explicit = item["explicit"].as_bool().or(title.explicit);
        if !self.title_matches(&title, item) {
            return (artist_points, reasons, explicit);
        }
        reasons[0] = "title matches";
        let (version_points, version_reason) = match (&self.title.recording, &title.recording) {
            (None, None) => (15, ""),
            (Some(expected), Some(actual)) => expected.points(actual),
            _ => (0, "recording version differs"),
        };
        if !version_reason.is_empty() {
            reasons.push(version_reason);
        }
        // A compatible version is weaker evidence without a matching artist credit.
        let version_points = if artist_points > 0 {
            version_points
        } else {
            version_points / 3
        };
        (50 + artist_points + version_points, reasons, explicit)
    }
}

fn artist_names(item: &Value) -> impl Iterator<Item = (&str, &Value)> {
    item["artists"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|credit| credit["name"].as_str().map(|name| (name, &credit["role"])))
}

fn item_title(item: &Value) -> Title {
    Title::parse(
        item["title"].as_str().unwrap_or(""),
        item["version"].as_str(),
    )
}

pub(super) fn explicit(item: &Value) -> Option<bool> {
    item["explicit"]
        .as_bool()
        .or_else(|| item_title(item).explicit)
}
