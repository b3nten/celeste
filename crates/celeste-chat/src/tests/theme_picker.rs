use super::*;
use crate::theme::{self, Theme};
use ratatui::{Terminal, style::Color};
use unicode_width::UnicodeWidthStr;

struct Restore(Theme);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = theme::select(self.0);
    }
}

fn color_at(app: &mut App, width: u16, height: u16, needle: &str) -> Color {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    for y in 0..height {
        let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
        if let Some(x) = row.find(needle) {
            let column = row[..x].width() as u16;
            return buffer[(column, y)].fg;
        }
    }
    panic!("{needle:?} not rendered");
}

#[tokio::test]
async fn theme_picker_lists_themes_and_applies_a_choice_from_both_screens() {
    let _restore = Restore(theme::current());
    let before = theme::current();
    for commands in [
        &crate::commands::session_list::COMMANDS,
        &crate::commands::chat::COMMANDS,
    ] {
        assert!(commands.lookup("theme").is_some());
    }

    let mut app = fixture();
    enter(&mut app, "/theme").await;
    let menu = app.menus.last().unwrap();
    assert_eq!(menu.title, "Theme");
    assert_eq!(
        menu.choices
            .iter()
            .map(|choice| choice.label.as_str())
            .collect::<Vec<_>>(),
        Theme::ALL.map(Theme::name)
    );
    assert_eq!(
        menu.selected,
        Theme::ALL
            .iter()
            .position(|theme| *theme == before)
            .unwrap()
    );
    let screen = render(&mut app, 96, 24);
    assert!(screen.contains("Theme"), "{screen}");
    for theme in Theme::ALL {
        assert!(screen.contains(theme.name()), "{screen}");
    }
    assert!(screen.contains("current"), "{screen}");

    // Esc closes the picker without changing the active theme.
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert!(app.menus.is_empty());
    assert_eq!(theme::current(), before);

    // In chat the picker overlays the draft and filters, preserving both the
    // draft and the selected theme's name while typing.
    start_chat(&mut app);
    type_text(&mut app, "draft /theme").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.menus.last().unwrap().title, "Theme");
    let target = Theme::ALL
        .iter()
        .copied()
        .find(|theme| *theme != before)
        .unwrap();
    type_text(&mut app, target.name()).await;
    let filtered = render(&mut app, 96, 24);
    assert!(filtered.contains(target.name()), "{filtered}");
    assert!(!filtered.contains(before.name()), "{filtered}");
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(theme::current(), target);
    assert!(app.menus.is_empty());
    assert_eq!(app.input.take(), "draft ");
    assert!(render(&mut app, 96, 24).contains(&format!("Theme: {}", target.name())));
}

#[tokio::test]
async fn theme_picker_mouse_choice_and_cached_transcript_repaint() {
    let _restore = Restore(theme::current());
    let first = Theme::ALL[0];
    let second = Theme::ALL[1];
    theme::select(first).unwrap();

    let mut app = fixture();
    start_chat(&mut app);
    app.transcript
        .reset(History::from_messages([Message::user("cached theme text")]));
    let before = color_at(&mut app, 80, 20, "cached theme text");

    enter(&mut app, "/theme").await;
    let picker = render(&mut app, 96, 24);
    app.handle(click(&picker, second.name())).await.unwrap();
    assert_eq!(theme::current(), second);

    let after = color_at(&mut app, 80, 20, "cached theme text");
    let mut fresh = fixture();
    start_chat(&mut fresh);
    fresh
        .transcript
        .reset(History::from_messages([Message::user("cached theme text")]));
    let expected = color_at(&mut fresh, 80, 20, "cached theme text");
    assert_eq!(after, expected);
    assert_ne!(after, before);
}
