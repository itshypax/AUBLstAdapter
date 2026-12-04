//! Release notes as a small Markdown subset, the same one the server turns into a Discord
//! post: `#` lines or a line that is all `**bold**` start a section, `-`, `*` or `•`
//! start a point, `**text**` is bold, everything else is plain text.

#[derive(Debug, PartialEq)]
pub enum Block {
    Heading(String),
    Point(String),
    Text(String),
}

pub fn parse(notes: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    for line in notes.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        let block = if let Some(title) = heading(line) {
            Block::Heading(title.to_string())
        } else if let Some(point) = ["- ", "* ", "• "].iter().find_map(|p| line.strip_prefix(p)) {
            Block::Point(point.trim().to_string())
        } else {
            Block::Text(line.to_string())
        };
        blocks.push(block);
    }
    blocks
}

fn heading(line: &str) -> Option<&str> {
    let hashes = line.len() - line.trim_start_matches('#').len();
    if (1..=3).contains(&hashes) && line[hashes..].starts_with(' ') {
        return Some(line[hashes..].trim());
    }
    let inner = line.strip_prefix("**")?.strip_suffix("**")?;
    (!inner.is_empty() && !inner.contains("**")).then_some(inner.trim())
}

/// Plain and bold parts of a line, in order; an unclosed `**` stays as written.
pub fn spans(text: &str) -> Vec<(&str, bool)> {
    let parts: Vec<&str> = text.split("**").collect();
    if parts.len().is_multiple_of(2) {
        return vec![(text, false)];
    }
    parts.into_iter().enumerate().filter(|(_, p)| !p.is_empty()).map(|(i, p)| (p, i % 2 == 1)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_points_and_text_come_apart() {
        let notes = "Kurz vorweg.\n\n**Wache 2 neu gebaut**\nDurchfahrtswache.\n\n## Fahrzeuge\n- 1-HLF-2 neu\n* GW-L 1:2\n• KTW mit RS";
        assert_eq!(
            parse(notes),
            [
                Block::Text("Kurz vorweg.".into()),
                Block::Heading("Wache 2 neu gebaut".into()),
                Block::Text("Durchfahrtswache.".into()),
                Block::Heading("Fahrzeuge".into()),
                Block::Point("1-HLF-2 neu".into()),
                Block::Point("GW-L 1:2".into()),
                Block::Point("KTW mit RS".into()),
            ]
        );
    }

    #[test]
    fn old_plain_notes_stay_plain() {
        assert_eq!(parse("Neuer AB-AS\n#5 behoben\n**fett** und mehr"), [
            Block::Text("Neuer AB-AS".into()),
            Block::Text("#5 behoben".into()),
            Block::Text("**fett** und mehr".into()),
        ]);
    }

    #[test]
    fn bold_spans_need_both_markers() {
        assert_eq!(spans("mit **STM** frei"), [("mit ", false), ("STM", true), (" frei", false)]);
        assert_eq!(spans("2 ** 3"), [("2 ** 3", false)]);
    }
}
