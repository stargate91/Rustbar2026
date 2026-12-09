use rb_core::TagMap;
use std::collections::HashMap;

/// Parses tags from a filename stem using a simple pattern like `%tracknumber% - %title%`
/// or `%artist% - %album% - %tracknumber% - %title%`.
pub fn guess_tags_from_filename(stem: &str, pattern: &str) -> Option<HashMap<String, String>> {
    // Split pattern into alternating literals and `%field%` placeholders.
    #[derive(Debug)]
    enum Part {
        Lit(String),
        Field(String),
    }

    let mut parts = Vec::new();
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(start) = rest.find('%') {
            if start > 0 {
                parts.push(Part::Lit(rest[..start].to_string()));
            }
            let after = &rest[start + 1..];
            let end = after.find('%')?;
            let field = after[..end].trim().to_ascii_uppercase();
            if field.is_empty() {
                return None;
            }
            parts.push(Part::Field(field));
            rest = &after[end + 1..];
        } else {
            parts.push(Part::Lit(rest.to_string()));
            break;
        }
    }

    if parts.is_empty() {
        return None;
    }

    let mut out = HashMap::new();
    let mut cursor = stem;
    for (idx, part) in parts.iter().enumerate() {
        match part {
            Part::Lit(lit) => {
                cursor = cursor.strip_prefix(lit.as_str())?;
            }
            Part::Field(field) => {
                // Find the next literal delimiter (if any) in `cursor`
                let next_lit = parts.get(idx + 1).and_then(|p| match p {
                    Part::Lit(l) => Some(l.as_str()),
                    Part::Field(_) => None,
                });
                let val = if let Some(delim) = next_lit {
                    let pos = cursor.find(delim)?;
                    let v = cursor[..pos].trim().to_string();
                    cursor = &cursor[pos..];
                    v
                } else {
                    let v = cursor.trim().to_string();
                    cursor = "";
                    v
                };
                if !val.is_empty() && field != "_" && field != "DUMMY" {
                    out.insert(field.clone(), val);
                }
            }
        }
    }
    Some(out)
}

pub fn apply_guessed_tags(tags: &mut TagMap, guessed: &HashMap<String, String>) {
    for (k, v) in guessed {
        tags.set_single(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guesses_track_and_title_from_stem() {
        let parsed = guess_tags_from_filename("03 - Everything In Its Right Place", "%tracknumber% - %title%").unwrap();
        assert_eq!(parsed.get("TRACKNUMBER").map(String::as_str), Some("03"));
        assert_eq!(
            parsed.get("TITLE").map(String::as_str),
            Some("Everything In Its Right Place")
        );
    }

    #[test]
    fn guesses_artist_album_track_title() {
        let parsed = guess_tags_from_filename(
            "Radiohead - Kid A - 01 - Everything",
            "%artist% - %album% - %tracknumber% - %title%",
        )
        .unwrap();
        assert_eq!(parsed.get("ARTIST").map(String::as_str), Some("Radiohead"));
        assert_eq!(parsed.get("ALBUM").map(String::as_str), Some("Kid A"));
        assert_eq!(parsed.get("TRACKNUMBER").map(String::as_str), Some("01"));
        assert_eq!(parsed.get("TITLE").map(String::as_str), Some("Everything"));
    }
}

