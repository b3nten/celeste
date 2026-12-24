use super::*;
use celeste_client::{ModelConfig, ProviderInfo};
use celeste_core::Reasoning;

fn providers() -> Vec<ProviderInfo> {
    vec![ProviderInfo {
        id: "p".into(),
        models: vec!["fast".into(), "smart".into()],
        details: Default::default(),
    }]
}

fn picker(current: Option<ModelConfig>, favourites: Vec<ModelConfig>) -> App {
    let mut app = fixture();
    app.pick_only = true;
    app.options = SessionOptions::new("", "");
    if let Some(config) = &current {
        app.options.set_main_model(config.clone());
    }
    app.menus
        .push(crate::models::eligible(current, providers(), favourites));
    app
}

fn render_picker(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw_picker(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn standalone_picker_enter_selects_esc_cancels_and_reasoning_steps() {
    let current = ModelConfig {
        provider: "p".into(),
        model: "fast".into(),
        reasoning: Some(Reasoning::High),
    };
    let mut app = picker(Some(current.clone()), vec![]);
    let screen = render_picker(&mut app, 96, 24);
    assert!(screen.contains("✦ Model"), "{screen}");
    assert!(screen.contains("› p • fast"), "{screen}");
    assert!(screen.contains("← high →"), "{screen}");
    assert!(!screen.contains("Enter a model ID"), "{screen}");

    app.handle(key(KeyCode::Right)).await.unwrap();
    assert!(render_picker(&mut app, 96, 24).contains("← max →"));
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(
        app.picked.take(),
        Some(ModelConfig {
            reasoning: Some(Reasoning::Max),
            ..current.clone()
        })
    );
    assert!(app.menus.is_empty());

    let mut app = picker(Some(current.clone()), vec![]);
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert!(app.menus.is_empty());
    assert!(app.picked.is_none());

    let mut app = picker(Some(current), vec![]);
    type_text(&mut app, "smart").await;
    let screen = render_picker(&mut app, 96, 24);
    assert!(screen.contains("› p • smart"), "{screen}");
    assert!(!screen.contains("p • fast"), "{screen}");
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(
        app.picked.take(),
        Some(ModelConfig {
            provider: "p".into(),
            model: "smart".into(),
            reasoning: None,
        })
    );
}

#[tokio::test]
async fn standalone_favourites_star_and_keep_their_reasoning() {
    let favourite = ModelConfig {
        provider: "p".into(),
        model: "fast".into(),
        reasoning: Some(Reasoning::Low),
    };
    let current = ModelConfig {
        provider: "p".into(),
        model: "smart".into(),
        reasoning: None,
    };
    let mut app = picker(Some(current), vec![favourite.clone()]);
    let screen = render_picker(&mut app, 96, 24);
    assert!(screen.contains("★ p • fast"), "{screen}");
    assert!(screen.contains("› p • smart"), "{screen}");
    type_text(&mut app, "fast").await;
    assert!(render_picker(&mut app, 96, 24).contains("← low →"));
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(app.picked.take(), Some(favourite));
}

#[tokio::test]
async fn standalone_budget_prompt_accepts_enter_and_escape() {
    let current = ModelConfig {
        provider: "p".into(),
        model: "fast".into(),
        reasoning: None,
    };
    let mut app = picker(Some(current), vec![]);
    app.handle(ctrl('b')).await.unwrap();
    assert!(render_picker(&mut app, 96, 24).contains("Reasoning budget"));
    type_text(&mut app, "0").await;
    let error = app.handle(key(KeyCode::Enter)).await.unwrap_err();
    app.error(error.to_string());
    assert!(render_picker(&mut app, 96, 24).contains("Enter a positive token count"));
    app.handle(key(KeyCode::Backspace)).await.unwrap();
    type_text(&mut app, "2048").await;
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(
        app.picked.take(),
        Some(ModelConfig {
            provider: "p".into(),
            model: "fast".into(),
            reasoning: Some(Reasoning::Budget(2048)),
        })
    );

    let mut app = picker(None, vec![]);
    app.handle(ctrl('b')).await.unwrap();
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert!(app.prompt.is_none() && !app.menus.is_empty());
    app.handle(key(KeyCode::Esc)).await.unwrap();
    assert!(app.menus.is_empty());
    assert!(app.picked.is_none());
}

#[tokio::test]
async fn standalone_hides_unregistered_favourites_and_has_no_manual_id() {
    let registered = ModelConfig {
        provider: "p".into(),
        model: "fast".into(),
        reasoning: Some(Reasoning::Low),
    };
    let unregistered = ModelConfig {
        provider: "ghost".into(),
        model: "missing".into(),
        reasoning: Some(Reasoning::High),
    };
    let mut app = picker(
        Some(unregistered.clone()),
        vec![unregistered, registered.clone()],
    );
    let screen = render_picker(&mut app, 96, 24);
    assert!(screen.contains("★ p • fast"), "{screen}");
    assert!(screen.contains("› ★ p • fast"), "{screen}");
    assert!(screen.contains("p • smart"), "{screen}");
    assert!(!screen.contains("ghost"), "{screen}");
    assert!(!screen.contains("missing"), "{screen}");
    assert!(!screen.contains("Enter a model ID"), "{screen}");
    app.handle(key(KeyCode::Enter)).await.unwrap();
    assert_eq!(
        app.picked.take(),
        Some(ModelConfig {
            reasoning: Some(Reasoning::Low),
            ..registered
        })
    );
}
