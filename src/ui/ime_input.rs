//! Shared IME event arbitration for file-list and folder-tree quick search.
use eframe::egui;

/// Native input may disable composition immediately before publishing its
/// result. A later preedit starts another composition, so do not skip a
/// genuine cancellation merely because there is some commit in the frame.
pub(super) fn commit_follows(events: &[egui::Event]) -> bool {
    events
        .iter()
        .find(|event| {
            matches!(
                event,
                egui::Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_))
            )
        })
        .is_some_and(|event| matches!(event, egui::Event::Ime(egui::ImeEvent::Commit(_))))
}

/// A native commit may also arrive as an ordinary Text event in the same
/// frame. Consume only one exact echo for each nonempty commit.
pub(super) struct CommitEchoes<'a>(Vec<&'a str>);

impl<'a> CommitEchoes<'a> {
    pub(super) fn new(events: impl Iterator<Item = &'a egui::ImeEvent>) -> Self {
        Self(
            events
                .filter_map(|event| match event {
                    egui::ImeEvent::Commit(text) if !text.is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect(),
        )
    }

    pub(super) fn consume(&mut self, text: &str) -> bool {
        if let Some(index) = self.0.iter().position(|&echo| echo == text) {
            self.0.remove(index);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_commit_echoes_are_consumed_once_and_never_match_empty_text() {
        let events = [
            egui::ImeEvent::Preedit("preedit".into()),
            egui::ImeEvent::Commit("a".into()),
            egui::ImeEvent::Commit("a".into()),
            egui::ImeEvent::Commit("".into()),
            egui::ImeEvent::Commit("\u{ac00}".into()),
        ];
        let mut echoes = CommitEchoes::new(events.iter());
        for text in ["preedit", "", "A", "ab"] {
            assert!(!echoes.consume(text));
        }
        assert!(echoes.consume("a"));
        assert!(echoes.consume("a"));
        assert!(!echoes.consume("a"));
        assert!(echoes.consume("\u{ac00}"));
        assert!(!echoes.consume("\u{ac00}"));
    }
}
