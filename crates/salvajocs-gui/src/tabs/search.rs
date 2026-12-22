//! The search field above the game lists of the Backup tab and the Restore sidebar.

use eframe::egui::{TextEdit, Ui};

/// What a list says when the search hides every game.
pub(crate) const NO_MATCH: &str = "No game matches the search.";

/// The search field, over the width left.
pub(crate) fn search_ui(ui: &mut Ui, search: &mut String) {
    ui.horizontal(|ui| {
        let label = ui.label("Search");
        let field = TextEdit::singleline(search).desired_width(f32::INFINITY);
        ui.add(field).labelled_by(label.id);
    });
}

/// Whether `title` has every word of `search`, in any order and ignoring case.
pub(crate) fn matches(title: &str, search: &str) -> bool {
    let title = title.to_lowercase();
    (search.to_lowercase().split_whitespace()).all(|word| title.contains(word))
}

#[cfg(test)]
mod tests;
