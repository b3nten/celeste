//! Bevy shell for the Ada-style talking portrait.
//!
//! The CPU side owns the simulation and paints the 336×372 vector scene with
//! `tiny-skia`. A `GridMaterial` shader turns that scene into the 112×62
//! shade-block grid on the GPU (see `grid.rs` / `shaders/grid.wgsl`). Voice
//! runs on a dedicated Tokio thread, so Bevy never blocks on the network,
//! microphone or audio callback.

use crate::grid::{GridMaterial, GridParams, GridPlugin};
use crate::portrait::{Ada, COLS, IdleKind, Mood, ROWS, SCENE_H, SCENE_W, Shape};
use bevy::{
    app::AppExit,
    asset::RenderAssetUsages,
    ecs::relationship::RelatedSpawnerCommands,
    image::ImageSampler,
    prelude::*,
    render::{
        render_resource::{Extent3d, TextureDimension, TextureFormat},
        view::screenshot::{Capturing, Screenshot, save_to_disk},
    },
    text::{Justify, LineBreak, TextLayout},
    window::{PresentMode, PrimaryWindow, WindowPlugin},
};
use celeste_client::{AssistantEvent, AudioMode, AudioOptions, Client, Reasoning, ServerTool};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

const WINDOW_W: f32 = 1280.0;
const WINDOW_H: f32 = 920.0;
const PANEL_W: f32 = 520.0;
const STAGE_W: f32 = WINDOW_W - PANEL_W;
/// Portrait size in world/logical pixels: 896×992 aspect, fitted to the stage.
const PORTRAIT_W: f32 = 704.0;
const PORTRAIT_H: f32 = PORTRAIT_W * 992.0 / 896.0;
const PORTRAIT_X: f32 = -WINDOW_W / 2.0 + STAGE_W / 2.0;
const PORTRAIT_Y: f32 = 50.0;
const PORTRAIT_SCREEN_LEFT: f32 = WINDOW_W / 2.0 + PORTRAIT_X - PORTRAIT_W / 2.0;
const PORTRAIT_SCREEN_TOP: f32 = WINDOW_H / 2.0 - PORTRAIT_Y - PORTRAIT_H / 2.0;

const DEMO_LINE: &str = "Hey, I'm Celeste. Black hair, black coffee, zero failing tests. Drop your bugs below, I'll bury them for you.";

const PANEL_BG: Color = Color::srgb_u8(0x22, 0x1c, 0x33);
const STAGE_BG: Color = Color::srgb_u8(0x14, 0x12, 0x1c);
const INK: Color = Color::srgb_u8(0xf5, 0xf0, 0xeb);
const SOFT: Color = Color::srgb_u8(0xb9, 0xae, 0xd0);
const LAVENDER: Color = Color::srgb_u8(0xc9, 0xb6, 0xf2);
const ROSE: Color = Color::srgb_u8(0xeb, 0x87, 0x9d);
const BUTTON_BG: Color = Color::srgb_u8(0x36, 0x2c, 0x50);
const BUTTON_HOVER: Color = Color::srgb_u8(0x44, 0x37, 0x64);
const BUTTON_SELECTED_INK: Color = Color::srgb_u8(0x1c, 0x15, 0x30);
const TEAL: Color = Color::srgb_u8(0x60, 0xf0, 0xe8);

// ---- voice worker ----

#[derive(Clone, Debug)]
enum UiMessage {
    Ready(Vec<String>),
    UserTranscript(String),
    SpeechStarted,
    ResponseStarted(u64),
    TextDelta { id: u64, text: String },
    ToolStarted(String),
    ToolFinished(bool),
    PlaybackStarted(u64),
    PlaybackFinished(u64),
    Interrupted,
    Done,
    Error(String),
    Level(f32),
    Muted(bool),
    Paused(bool),
    Closed,
}

#[derive(Clone, Copy, Debug)]
enum WorkerCommand {
    ToggleMute,
    TogglePause,
    Interrupt,
    Quit,
}

struct VoiceConfig {
    raw: bool,
    web: bool,
}

fn spawn_worker(
    sender: mpsc::Sender<UiMessage>,
    config: VoiceConfig,
) -> tokio::sync::mpsc::UnboundedSender<WorkerCommand> {
    let (commands, command_rx) = tokio::sync::mpsc::unbounded_channel();
    let _ = thread::Builder::new()
        .name("celeste-avatar-voice".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = sender.send(UiMessage::Error(error.to_string()));
                    let _ = sender.send(UiMessage::Closed);
                    return;
                }
            };
            runtime.block_on(async move {
                if let Err(error) = run_voice(&sender, command_rx, config).await {
                    let _ = sender.send(UiMessage::Error(error.to_string()));
                }
                let _ = sender.send(UiMessage::Closed);
            });
        });
    commands
}

async fn run_voice(
    sender: &mpsc::Sender<UiMessage>,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<WorkerCommand>,
    config: VoiceConfig,
) -> anyhow::Result<()> {
    let client = Client::local()
        .map_err(|e| anyhow::anyhow!("connecting to the local Celeste server: {e}"))?;
    let mut builder = client
        .assistant()
        .instructions(
            "You are Celeste, a warm, curious, slightly mischievous AI companion. \
             You are talking aloud through a small glowing avatar. Keep replies conversational \
             and concise; ask a genuine question when you're curious, and give the user room to reply.",
        )
        .reasoning(Reasoning::Low);
    if config.web {
        builder = builder
            .server_tool(ServerTool::WebSearch)
            .server_tool(ServerTool::WebFetch);
    }
    let mut assistant = builder
        .voice()
        .connect()
        .await
        .map_err(|e| anyhow::anyhow!("starting the realtime voice assistant (is the server built with --features voice?): {e}"))?;
    let audio_options = AudioOptions {
        audio: config.raw.then_some(AudioMode::Raw),
        ..Default::default()
    };
    let audio = assistant
        .start_audio_with(audio_options)
        .await
        .map_err(|e| anyhow::anyhow!("opening the microphone and speakers: {e}"))?;
    let _ = sender.send(UiMessage::Ready(assistant.tools().to_vec()));

    let mut current_response = 0u64;
    let mut ticker = tokio::time::interval(Duration::from_millis(33));
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let _ = sender.send(UiMessage::Level(audio.output_level()));
            }
            command = commands.recv() => match command {
                Some(WorkerCommand::ToggleMute) => {
                    if audio.is_muted() { audio.unmute(); } else { audio.mute(); }
                    let _ = sender.send(UiMessage::Muted(audio.is_muted()));
                }
                Some(WorkerCommand::TogglePause) => {
                    if audio.is_paused() { audio.resume(); } else { audio.pause(); }
                    let _ = sender.send(UiMessage::Paused(audio.is_paused()));
                }
                Some(WorkerCommand::Interrupt) => {
                    let _ = assistant.interrupt().await;
                }
                Some(WorkerCommand::Quit) | None => break,
            },
            event = assistant.next() => {
                match event {
                    Ok(Some(event)) => {
                        let message = match event {
                            AssistantEvent::UserTranscript(text) => UiMessage::UserTranscript(text),
                            AssistantEvent::SpeechStarted => UiMessage::SpeechStarted,
                            AssistantEvent::ResponseStarted { id }
                            | AssistantEvent::VerbatimStarted { id } => {
                                current_response = id;
                                UiMessage::ResponseStarted(id)
                            }
                            AssistantEvent::TextDelta(text) => UiMessage::TextDelta {
                                id: current_response,
                                text,
                            },
                            AssistantEvent::ToolStarted { name, .. }
                            | AssistantEvent::ServerTool { name, .. } => UiMessage::ToolStarted(name),
                            AssistantEvent::ToolFinished { success, .. } => UiMessage::ToolFinished(success),
                            AssistantEvent::PlaybackStarted { id } => UiMessage::PlaybackStarted(id),
                            AssistantEvent::PlaybackFinished { id } => UiMessage::PlaybackFinished(id),
                            AssistantEvent::Interrupted { .. } => UiMessage::Interrupted,
                            AssistantEvent::Done { .. } => UiMessage::Done,
                            AssistantEvent::Error(message) => UiMessage::Error(message),
                            AssistantEvent::Lagged(_) | AssistantEvent::Timing(_) => continue,
                            _ => continue,
                        };
                        let _ = sender.send(message);
                    }
                    Ok(None) => break,
                    Err(error) => return Err(anyhow::anyhow!("voice connection lost: {error}")),
                }
            }
        }
    }
    drop(audio);
    assistant.close().await;
    Ok(())
}

// ---- resources ----

#[derive(Resource)]
struct UiInbox(Arc<Mutex<mpsc::Receiver<UiMessage>>>);

#[derive(Resource)]
struct WorkerCommands(Option<tokio::sync::mpsc::UnboundedSender<WorkerCommand>>);

impl WorkerCommands {
    fn send(&self, command: WorkerCommand) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(command);
        }
    }
}

#[derive(Resource)]
struct ScreenshotConfig {
    path: Option<PathBuf>,
    frames: u32,
    requested: bool,
    wait_after_request: u32,
    key_counter: u32,
}

impl ScreenshotConfig {
    fn next_key_path(&mut self) -> PathBuf {
        let path = PathBuf::from(format!("celeste-avatar-{}.png", self.key_counter));
        self.key_counter += 1;
        path
    }
}

#[derive(Resource)]
struct Avatar(Ada);

#[derive(Resource, Clone)]
struct Fonts {
    sans: Handle<Font>,
    sans_bold: Handle<Font>,
    mono: Handle<Font>,
}

#[derive(Resource)]
struct AvatarAssets {
    scene: Handle<Image>,
    grain: Handle<Image>,
    material: Handle<GridMaterial>,
}

#[derive(Resource)]
struct VoiceUi {
    status: String,
    connected: bool,
    listening: bool,
    thinking: bool,
    speaking: bool,
    muted: bool,
    paused: bool,
    in_assistant: bool,
    transcript: String,
    responses: HashMap<u64, String>,
    current_response: Option<u64>,
    active_playback: Option<u64>,
    last_assistant: Option<String>,
    level: f32,
    acc: f32,
    standalone: bool,
    demo: bool,
    demo_next: f32,
    say_pending: Option<String>,
    say_at: f32,
    idle_caption: String,
    /// `true` shows the raw 336×372 vector scene instead of the block grid.
    scene_view: bool,
}

impl VoiceUi {
    fn new(standalone: bool, demo: bool, say: Option<String>, scene_view: bool) -> Self {
        let idle_caption = if standalone {
            "Click an idle or a mood. Move the mouse — she's watching.".into()
        } else {
            "Say something when you're ready.".into()
        };
        Self {
            status: if standalone {
                if say.is_some() {
                    "Mouthing it silently".into()
                } else {
                    "Demo mode".into()
                }
            } else {
                "Connecting to Celeste...".into()
            },
            connected: standalone,
            listening: false,
            thinking: false,
            speaking: false,
            muted: false,
            paused: false,
            in_assistant: false,
            transcript: String::new(),
            responses: HashMap::new(),
            current_response: None,
            active_playback: None,
            last_assistant: None,
            level: 0.0,
            acc: 0.0,
            standalone,
            demo: demo && say.is_none(),
            demo_next: 0.9,
            say_pending: say,
            say_at: 0.9,
            idle_caption,
            scene_view,
        }
    }

    fn append_line(&mut self, prefix: &str, text: &str) {
        if !self.transcript.is_empty() {
            self.transcript.push('\n');
        }
        self.transcript.push_str(prefix);
        self.transcript.push_str(text);
        self.trim_transcript();
    }

    fn append_delta(&mut self, delta: &str) {
        if !self.in_assistant {
            if !self.transcript.is_empty() {
                self.transcript.push('\n');
            }
            self.transcript.push_str("Celeste: ");
            self.in_assistant = true;
        }
        self.transcript.push_str(delta);
        self.trim_transcript();
    }

    fn trim_transcript(&mut self) {
        const LIMIT: usize = 320;
        if self.transcript.len() <= LIMIT {
            return;
        }
        let mut cut = self.transcript.len() - LIMIT;
        while cut < self.transcript.len() && !self.transcript.is_char_boundary(cut) {
            cut += 1;
        }
        let cut = self.transcript[cut..]
            .find('\n')
            .map_or(cut, |offset| cut + offset + 1);
        self.transcript.drain(..cut);
    }

    fn quiet_status(&self) -> String {
        if self.muted {
            "Muted  ·  microphone is off".into()
        } else if self.paused {
            "Paused  ·  playback is held".into()
        } else {
            self.status.clone()
        }
    }
}

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
enum UiAction {
    Idle(IdleKind),
    Mood(Mood),
    Shape(Shape),
    Auto,
    Mute,
    Pause,
    View,
}

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
enum UiTextKind {
    Status,
    Transcript,
    Title,
    Subtitle,
    Hint,
}

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
enum CaptionPart {
    Before,
    Current,
    After,
}

// ---- app ----

pub fn run() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let value = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let config = VoiceConfig {
        raw: flag("--raw"),
        web: !flag("--no-web"),
    };
    let screenshot_path = value("--screenshot").map(PathBuf::from);
    if let Some(parent) = screenshot_path.as_ref().and_then(|path| path.parent())
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let say = value("--say");
    let scene_view = flag("--scene");
    let initial_mood = value("--mood").and_then(|s| Mood::from_name(&s));
    let initial_idle = value("--idle").and_then(|s| IdleKind::from_name(&s));
    let initial_hold = value("--hold").and_then(|s| {
        Shape::ALL
            .into_iter()
            .find(|shape| shape.name().eq_ignore_ascii_case(&s))
    });
    let pose_only = initial_idle.is_some() || initial_hold.is_some();
    let demo = flag("--demo") && !pose_only && say.is_none();
    let standalone = demo || say.is_some() || pose_only;

    let mut ada = Ada::new();
    if let Some(mood) = initial_mood {
        ada.set_mood(mood);
    }
    if let Some(kind) = initial_idle {
        ada.act(kind);
    }
    if let Some(shape) = initial_hold {
        ada.set_held(Some(shape));
    }

    let (sender, receiver) = mpsc::channel();
    let commands = if standalone {
        None
    } else {
        Some(spawn_worker(sender.clone(), config))
    };

    App::new()
        .add_plugins(
            DefaultPlugins
                .set(WindowPlugin {
                    primary_window: Some(Window {
                        title: "Celeste".into(),
                        resolution: (WINDOW_W as u32, WINDOW_H as u32).into(),
                        present_mode: PresentMode::AutoVsync,
                        resizable: false,
                        ..default()
                    }),
                    ..default()
                })
                .set(ImagePlugin::default_nearest()),
        )
        .add_plugins(GridPlugin)
        .insert_resource(UiInbox(Arc::new(Mutex::new(receiver))))
        .insert_resource(WorkerCommands(commands))
        .insert_resource(Avatar(ada))
        .insert_resource(VoiceUi::new(standalone, demo, say, scene_view))
        .insert_resource(ScreenshotConfig {
            path: screenshot_path,
            frames: 0,
            requested: false,
            wait_after_request: 0,
            key_counter: 0,
        })
        .add_systems(Startup, setup)
        .add_systems(
            Update,
            (
                read_ui,
                handle_input,
                handle_buttons,
                track_cursor,
                animate_avatar,
                update_texts,
                update_buttons,
                screenshot_system,
            )
                .chain(),
        )
        .run();
    Ok(())
}

fn setup(
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<GridMaterial>>,
    mut fonts: ResMut<Assets<Font>>,
    mut avatar: ResMut<Avatar>,
    voice: Res<VoiceUi>,
) {
    commands.insert_resource(ClearColor(STAGE_BG));
    commands.spawn(Camera2d);

    // Paint the first scene so the texture has content on frame zero.
    avatar.0.draw();
    let scene_data = avatar.0.scene().data().to_vec();
    let mut scene_image = Image::new(
        Extent3d {
            width: SCENE_W,
            height: SCENE_H,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        scene_data,
        TextureFormat::Rgba8Unorm,
        RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
    );
    scene_image.sampler = ImageSampler::nearest();
    let scene = images.add(scene_image);

    let grain_bytes: Vec<u8> = avatar
        .0
        .grain()
        .iter()
        .flat_map(|g| g.to_le_bytes())
        .collect();
    let mut grain_image = Image::new(
        Extent3d {
            width: COLS as u32,
            height: ROWS as u32,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        grain_bytes,
        TextureFormat::R32Float,
        RenderAssetUsages::MAIN_WORLD | RenderAssetUsages::RENDER_WORLD,
    );
    grain_image.sampler = ImageSampler::nearest();
    let grain = images.add(grain_image);

    let material = materials.add(GridMaterial {
        params: GridParams {
            mode: Vec4::new(if voice.scene_view { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0),
        },
        scene: scene.clone(),
        grain: grain.clone(),
    });
    commands.insert_resource(AvatarAssets {
        scene,
        grain,
        material: material.clone(),
    });

    commands.spawn((
        Mesh2d(meshes.add(Rectangle::new(PORTRAIT_W, PORTRAIT_H))),
        MeshMaterial2d(material),
        Transform::from_xyz(PORTRAIT_X, PORTRAIT_Y, 0.0),
    ));

    let font_sans = fonts.add(Font::from_bytes(
        include_bytes!("../assets/FiraSans-Regular.ttf").to_vec(),
    ));
    let font_bold = fonts.add(Font::from_bytes(
        include_bytes!("../assets/FiraSans-Bold.ttf").to_vec(),
    ));
    let font_mono = fonts.add(Font::from_bytes(
        include_bytes!("../assets/FiraMono-Medium.ttf").to_vec(),
    ));
    let font_res = Fonts {
        sans: font_sans,
        sans_bold: font_bold,
        mono: font_mono,
    };
    commands.insert_resource(font_res.clone());

    spawn_caption(&mut commands, &font_res);
    spawn_panel(&mut commands, &font_res);
}

fn text_font(font: &Handle<Font>, size: f32) -> TextFont {
    TextFont {
        font: font.clone().into(),
        font_size: size.into(),
        ..default()
    }
}

fn spawn_caption(commands: &mut Commands, fonts: &Fonts) {
    commands
        .spawn((
            Text::new(""),
            text_font(&fonts.sans, 18.0),
            TextColor(SOFT),
            TextLayout::new(Justify::Center, LineBreak::WordBoundary),
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(40.0),
                top: Val::Px(804.0),
                width: Val::Px(STAGE_W - 80.0),
                height: Val::Px(104.0),
                ..default()
            },
        ))
        .with_children(|parent| {
            for (part, font, color) in [
                (CaptionPart::Before, &fonts.sans, SOFT),
                (CaptionPart::Current, &fonts.sans_bold, ROSE),
                (CaptionPart::After, &fonts.sans, SOFT),
            ] {
                parent.spawn((
                    TextSpan::new(""),
                    part,
                    text_font(font, 18.0),
                    TextColor(color),
                ));
            }
        });
}

fn spawn_panel(commands: &mut Commands, fonts: &Fonts) {
    commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                left: Val::Px(STAGE_W),
                top: Val::Px(0.0),
                width: Val::Px(PANEL_W),
                height: Val::Px(WINDOW_H),
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::Stretch,
                padding: UiRect::px(34.0, 34.0, 28.0, 22.0),
                row_gap: Val::Px(9.0),
                overflow: Overflow::clip(),
                ..default()
            },
            BackgroundColor(PANEL_BG),
        ))
        .with_children(|panel| {
            panel.spawn((
                Text::new("Celeste"),
                text_font(&fonts.sans_bold, 46.0),
                TextColor(LAVENDER),
                UiTextKind::Title,
            ));
            panel.spawn((
                Text::new("Talking portrait  ·  say something"),
                text_font(&fonts.sans, 17.0),
                TextColor(SOFT),
                UiTextKind::Subtitle,
            ));
            panel.spawn((
                Text::new("Connecting to Celeste..."),
                text_font(&fonts.sans, 15.0),
                TextColor(TEAL),
                TextLayout::new(Justify::Left, LineBreak::WordBoundary),
                UiTextKind::Status,
            ));
            // Compact transcript tail.
            panel
                .spawn(Node {
                    width: Val::Percent(100.0),
                    height: Val::Px(92.0),
                    overflow: Overflow::clip(),
                    ..default()
                })
                .with_children(|box_parent| {
                    box_parent.spawn((
                        Text::new(""),
                        text_font(&fonts.sans, 14.0),
                        TextColor(SOFT),
                        TextLayout::new(Justify::Left, LineBreak::WordBoundary),
                        UiTextKind::Transcript,
                    ));
                });

            // Idles
            spawn_label(panel, fonts, "Idles");
            spawn_row(panel, |row| {
                for kind in IdleKind::ALL {
                    spawn_button(row, fonts, kind.name(), UiAction::Idle(kind));
                }
            });
            spawn_row(panel, |row| {
                spawn_button(row, fonts, "Auto idles: on", UiAction::Auto);
                spawn_button(row, fonts, "Mute", UiAction::Mute);
                spawn_button(row, fonts, "Pause", UiAction::Pause);
                spawn_button(row, fonts, "Vector scene", UiAction::View);
            });

            // Mood
            spawn_label(panel, fonts, "Mood");
            spawn_row(panel, |row| {
                for mood in Mood::ALL {
                    spawn_button(row, fonts, mood.name(), UiAction::Mood(mood));
                }
            });

            // Hold a mouth shape
            spawn_label(panel, fonts, "Hold a mouth shape");
            spawn_row(panel, |row| {
                for shape in Shape::ALL {
                    spawn_button(row, fonts, shape.label(), UiAction::Shape(shape));
                }
            });

            panel.spawn((
                Text::new("Space mute  ·  P pause  ·  S save PNG  ·  Esc quit"),
                text_font(&fonts.mono, 13.0),
                TextColor(SOFT),
                Node {
                    margin: UiRect::top(Val::Px(4.0)),
                    ..default()
                },
                UiTextKind::Hint,
            ));
            panel.spawn((
                Text::new("1–6 idles  ·  Z X C V B N moods  ·  I auto  ·  G view"),
                text_font(&fonts.mono, 13.0),
                TextColor(SOFT),
                UiTextKind::Hint,
            ));
        });
}

fn spawn_label(parent: &mut RelatedSpawnerCommands<ChildOf>, fonts: &Fonts, text: &str) {
    parent.spawn((
        Text::new(text),
        text_font(&fonts.sans_bold, 17.0),
        TextColor(INK),
        Node {
            margin: UiRect::top(Val::Px(5.0)),
            ..default()
        },
    ));
}

fn spawn_row(
    parent: &mut RelatedSpawnerCommands<ChildOf>,
    build: impl FnOnce(&mut RelatedSpawnerCommands<ChildOf>),
) {
    parent
        .spawn(Node {
            width: Val::Percent(100.0),
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::Wrap,
            align_items: AlignItems::Center,
            column_gap: Val::Px(7.0),
            row_gap: Val::Px(7.0),
            ..default()
        })
        .with_children(|row| build(row));
}

#[allow(deprecated)]
fn spawn_button(
    parent: &mut RelatedSpawnerCommands<ChildOf>,
    fonts: &Fonts,
    label: &str,
    action: UiAction,
) {
    parent
        .spawn((
            action,
            Node {
                padding: UiRect::px(13.0, 13.0, 6.0, 6.0),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                border_radius: BorderRadius::all(Val::Px(4.0)),
                ..default()
            },
            BackgroundColor(BUTTON_BG),
            Interaction::None,
        ))
        .with_children(|button| {
            button.spawn((
                Text::new(label),
                text_font(&fonts.sans, 16.0),
                TextColor(INK),
            ));
        });
}

// ---- systems ----

fn read_ui(inbox: Res<UiInbox>, mut voice: ResMut<VoiceUi>, mut avatar: ResMut<Avatar>) {
    let Ok(receiver) = inbox.0.lock() else {
        return;
    };
    while let Ok(message) = receiver.try_recv() {
        match message {
            UiMessage::Ready(tools) => {
                voice.connected = true;
                voice.status = if tools.is_empty() {
                    "Listening".into()
                } else {
                    format!("Listening  ·  {}", tools.join(" / "))
                };
                voice.transcript.clear();
                voice.in_assistant = false;
            }
            UiMessage::UserTranscript(text) => {
                voice.listening = false;
                voice.thinking = true;
                voice.speaking = false;
                voice.in_assistant = false;
                voice.append_line("You: ", &text);
                voice.status = "Thinking...".into();
            }
            UiMessage::SpeechStarted => {
                voice.listening = true;
                voice.speaking = false;
                voice.thinking = false;
                voice.status = "Listening...".into();
            }
            UiMessage::ResponseStarted(id) => {
                voice.thinking = true;
                voice.in_assistant = false;
                voice.current_response = Some(id);
                voice.responses.insert(id, String::new());
                voice.status = "Thinking...".into();
            }
            UiMessage::TextDelta { id, text } => {
                let full = voice.responses.entry(id).or_default();
                full.push_str(&text);
                let full = full.clone();
                voice.thinking = false;
                voice.append_delta(&text);
                voice.last_assistant = Some(full.clone());
                if voice.active_playback == Some(id) || avatar.0.is_talking() {
                    avatar.0.update_speech_text(id, &full);
                    voice.status = "Speaking".into();
                } else {
                    voice.status = "Responding...".into();
                }
            }
            UiMessage::ToolStarted(name) => {
                voice.thinking = true;
                voice.status = format!("Using {name}...");
            }
            UiMessage::ToolFinished(success) => {
                voice.status = if success {
                    "Thinking..."
                } else {
                    "Tool failed"
                }
                .into();
            }
            UiMessage::PlaybackStarted(id) => {
                voice.speaking = true;
                voice.thinking = false;
                voice.active_playback = Some(id);
                voice.status = "Speaking".into();
                let text = voice.responses.get(&id).cloned().unwrap_or_default();
                if !text.is_empty() {
                    voice.last_assistant = Some(text.clone());
                }
                avatar.0.playback_started(id, &text);
            }
            UiMessage::PlaybackFinished(id) => {
                voice.speaking = false;
                voice.level = 0.0;
                if voice.active_playback == Some(id) {
                    voice.active_playback = None;
                }
                avatar.0.playback_finished(id);
                voice.status = if voice.thinking {
                    "Thinking...".into()
                } else {
                    "Listening".into()
                };
            }
            UiMessage::Interrupted => {
                voice.speaking = false;
                voice.thinking = false;
                voice.in_assistant = false;
                voice.level = 0.0;
                voice.active_playback = None;
                avatar.0.interrupt_speech();
                voice.status = "Listening".into();
            }
            UiMessage::Done => {
                voice.thinking = false;
                voice.in_assistant = false;
                if voice.active_playback.is_none() {
                    voice.speaking = false;
                    voice.status = "Listening".into();
                }
            }
            UiMessage::Error(message) => {
                voice.status = format!("Error: {message}");
            }
            UiMessage::Level(level) => {
                voice.level = level;
            }
            UiMessage::Muted(muted) => {
                voice.muted = muted;
            }
            UiMessage::Paused(paused) => {
                voice.paused = paused;
            }
            UiMessage::Closed => {
                voice.connected = false;
                voice.speaking = false;
                voice.thinking = false;
                voice.level = 0.0;
                voice.active_playback = None;
                avatar.0.interrupt_speech();
                if !voice.status.starts_with("Error:") {
                    voice.status = "Disconnected".into();
                }
            }
        }
    }
}

fn interrupt_for_action(voice: &mut VoiceUi, worker: &WorkerCommands, avatar: &mut Ada) {
    if avatar.is_talking() || voice.speaking {
        worker.send(WorkerCommand::Interrupt);
        voice.speaking = false;
        voice.active_playback = None;
        voice.level = 0.0;
        if !voice.standalone {
            voice.status = "Listening".into();
        }
    }
}

fn perform_action(
    action: UiAction,
    voice: &mut VoiceUi,
    worker: &WorkerCommands,
    avatar: &mut Ada,
) {
    match action {
        UiAction::Idle(kind) => {
            interrupt_for_action(voice, worker, avatar);
            avatar.toggle_idle(kind);
        }
        UiAction::Mood(mood) => avatar.set_mood(mood),
        UiAction::Shape(shape) => {
            if avatar.held == Some(shape) {
                avatar.set_held(None);
            } else {
                interrupt_for_action(voice, worker, avatar);
                avatar.set_held(Some(shape));
            }
        }
        UiAction::Auto => {
            let auto = !avatar.auto;
            avatar.set_auto(auto);
        }
        UiAction::Mute => {
            if worker.0.is_some() {
                worker.send(WorkerCommand::ToggleMute);
            } else {
                voice.muted = !voice.muted;
            }
        }
        UiAction::Pause => {
            if worker.0.is_some() {
                worker.send(WorkerCommand::TogglePause);
            } else {
                voice.paused = !voice.paused;
            }
        }
        UiAction::View => {
            voice.scene_view = !voice.scene_view;
        }
    }
}

#[allow(deprecated)]
fn handle_buttons(
    mut interactions: Query<(&Interaction, &UiAction), Changed<Interaction>>,
    mut avatar: ResMut<Avatar>,
    mut voice: ResMut<VoiceUi>,
    worker: Res<WorkerCommands>,
) {
    for (interaction, action) in &mut interactions {
        if *interaction == Interaction::Pressed {
            perform_action(*action, &mut voice, &worker, &mut avatar.0);
        }
    }
}

fn handle_input(
    keys: Res<ButtonInput<KeyCode>>,
    mut commands: Commands,
    worker: Res<WorkerCommands>,
    mut screenshot: ResMut<ScreenshotConfig>,
    mut avatar: ResMut<Avatar>,
    mut voice: ResMut<VoiceUi>,
    mut exit: MessageWriter<AppExit>,
) {
    let idle_keys = [
        (KeyCode::Digit1, IdleKind::Sip),
        (KeyCode::Digit2, IdleKind::Vape),
        (KeyCode::Digit3, IdleKind::Phone),
        (KeyCode::Digit4, IdleKind::EyeRoll),
        (KeyCode::Digit5, IdleKind::HairFlip),
        (KeyCode::Digit6, IdleKind::Gum),
    ];
    for (key, kind) in idle_keys {
        if keys.just_pressed(key) {
            perform_action(UiAction::Idle(kind), &mut voice, &worker, &mut avatar.0);
        }
    }
    let mood_keys = [
        (KeyCode::KeyZ, Mood::Smize),
        (KeyCode::KeyX, Mood::Pout),
        (KeyCode::KeyC, Mood::Warm),
        (KeyCode::KeyV, Mood::Unbothered),
        (KeyCode::KeyB, Mood::Sad),
        (KeyCode::KeyN, Mood::Shook),
        (KeyCode::F1, Mood::Smize),
        (KeyCode::F2, Mood::Pout),
        (KeyCode::F3, Mood::Warm),
        (KeyCode::F4, Mood::Unbothered),
        (KeyCode::F5, Mood::Sad),
        (KeyCode::F6, Mood::Shook),
    ];
    for (key, mood) in mood_keys {
        if keys.just_pressed(key) {
            perform_action(UiAction::Mood(mood), &mut voice, &worker, &mut avatar.0);
        }
    }
    if keys.just_pressed(KeyCode::KeyI) {
        perform_action(UiAction::Auto, &mut voice, &worker, &mut avatar.0);
    }
    if keys.just_pressed(KeyCode::KeyG) {
        perform_action(UiAction::View, &mut voice, &worker, &mut avatar.0);
    }
    if keys.just_pressed(KeyCode::Space) {
        perform_action(UiAction::Mute, &mut voice, &worker, &mut avatar.0);
    }
    if keys.just_pressed(KeyCode::KeyP) {
        perform_action(UiAction::Pause, &mut voice, &worker, &mut avatar.0);
    }
    if keys.just_pressed(KeyCode::KeyS) || keys.just_pressed(KeyCode::F12) {
        let path = screenshot.next_key_path();
        commands
            .spawn(Screenshot::primary_window())
            .observe(save_to_disk(path));
    }
    if keys.just_pressed(KeyCode::Escape) {
        worker.send(WorkerCommand::Quit);
        exit.write(AppExit::Success);
    }
}

fn track_cursor(
    windows: Query<&Window, With<PrimaryWindow>>,
    mut avatar: ResMut<Avatar>,
    mut last: Local<Option<Vec2>>,
) {
    let Ok(window) = windows.single() else {
        return;
    };
    let Some(pos) = window.cursor_position() else {
        return;
    };
    let moved = last.is_none_or(|prev| prev.distance(pos) > 0.01);
    *last = Some(pos);
    if !moved {
        return;
    }
    // Same normalization as the demo's pointermove handler: relative to the
    // canvas rect, scaled by half the window size.
    let nx = (pos.x - PORTRAIT_SCREEN_LEFT - PORTRAIT_W / 2.0) / (WINDOW_W * 0.5);
    let ny = (pos.y - PORTRAIT_SCREEN_TOP - PORTRAIT_H * 0.45) / (WINDOW_H * 0.5);
    avatar.0.set_cursor(nx, ny);
}

fn animate_avatar(
    time: Res<Time>,
    mut avatar: ResMut<Avatar>,
    mut voice: ResMut<VoiceUi>,
    mut images: ResMut<Assets<Image>>,
    mut materials: ResMut<Assets<GridMaterial>>,
    assets: Res<AvatarAssets>,
    mut grain_bytes: Local<Vec<u8>>,
) {
    let dt = time.delta_secs().min(0.05);
    voice.acc += dt;
    if voice.acc < 1.0 / 34.0 {
        return;
    }
    let step_dt = voice.acc;
    voice.acc = 0.0;

    let ada = &mut avatar.0;
    ada.set_audio_level(voice.level);

    // Standalone mouthing: --say plays once; --demo loops a sample line.
    if voice.standalone {
        let t = ada.time();
        if let Some(text) = voice.say_pending.clone() {
            if t >= voice.say_at {
                voice.say_pending = None;
                voice.last_assistant = Some(text.clone());
                ada.start_speech(0, &text, true);
                voice.status = "Mouthing it silently".into();
                voice.demo_next = f32::INFINITY;
            }
        } else if voice.demo && !ada.is_talking() && ada.held.is_none() && t >= voice.demo_next {
            voice.last_assistant = Some(DEMO_LINE.into());
            ada.start_speech(0, DEMO_LINE, true);
            voice.status = "Mouthing a sample line".into();
            voice.demo_next = t + 18.0;
        }
        if voice.standalone && !ada.is_talking() && voice.status.starts_with("Mouthing") {
            voice.status = if voice.demo {
                "Demo mode".into()
            } else {
                "Ready".into()
            };
        }
    }

    ada.step(step_dt);
    ada.draw();

    if let Some(mut image) = images.get_mut(&assets.scene)
        && let Some(data) = image.data.as_mut()
        && data.len() == ada.scene().data().len()
    {
        data.copy_from_slice(ada.scene().data());
    }
    if let Some(mut image) = images.get_mut(&assets.grain)
        && let Some(data) = image.data.as_mut()
    {
        grain_bytes.clear();
        for g in ada.grain() {
            grain_bytes.extend_from_slice(&g.to_le_bytes());
        }
        if data.len() == grain_bytes.len() {
            data.copy_from_slice(grain_bytes.as_slice());
        }
    }
    let mode = if voice.scene_view { 1.0 } else { 0.0 };
    if let Some(mut material) = materials.get_mut(&assets.material)
        && material.params.mode.x != mode
    {
        material.params.mode.x = mode;
    }
}

/// Keep idle captions to about three lines under the portrait.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn update_texts(
    avatar: Res<Avatar>,
    voice: Res<VoiceUi>,
    mut texts: Query<(&mut Text, &mut TextColor, &UiTextKind), Without<CaptionPart>>,
    mut caption: Query<(&mut TextSpan, &mut TextColor, &CaptionPart), Without<UiTextKind>>,
) {
    for (mut text, mut color, kind) in &mut texts {
        match kind {
            UiTextKind::Status => {
                let status = voice.quiet_status();
                if text.0 != status {
                    text.0 = status;
                }
                color.0 = if voice.status.starts_with("Error:") {
                    ROSE
                } else if voice.thinking {
                    LAVENDER
                } else if voice.speaking {
                    TEAL
                } else {
                    Color::srgb_u8(0x8c, 0xd9, 0xc7)
                };
            }
            UiTextKind::Transcript => {
                if text.0 != voice.transcript {
                    text.0 = voice.transcript.clone();
                }
            }
            UiTextKind::Title | UiTextKind::Subtitle | UiTextKind::Hint => {}
        }
    }

    let (before, current, after) = if let Some(cap) = avatar.0.caption() {
        (cap.before, cap.current, cap.after)
    } else if let Some(last) = &voice.last_assistant {
        (truncate_chars(last, 240), String::new(), String::new())
    } else {
        (voice.idle_caption.clone(), String::new(), String::new())
    };
    for (mut span, mut color, part) in &mut caption {
        let (value, c) = match part {
            CaptionPart::Before => (&before, SOFT),
            CaptionPart::Current => (&current, ROSE),
            CaptionPart::After => (&after, SOFT),
        };
        if span.0 != *value {
            span.0 = value.clone();
        }
        color.0 = c;
    }
}

#[allow(deprecated, clippy::type_complexity)]
fn update_buttons(
    avatar: Res<Avatar>,
    voice: Res<VoiceUi>,
    mut buttons: Query<(&UiAction, &Interaction, &mut BackgroundColor, &Children), Without<Text>>,
    mut label_colors: Query<
        &mut TextColor,
        (With<Text>, Without<UiTextKind>, Without<CaptionPart>),
    >,
    mut label_texts: Query<&mut Text, (Without<UiTextKind>, Without<CaptionPart>)>,
) {
    for (action, interaction, mut bg, children) in &mut buttons {
        let selected = match action {
            UiAction::Idle(kind) => avatar.0.idle == Some(*kind),
            UiAction::Mood(mood) => avatar.0.mood == *mood,
            UiAction::Shape(shape) => avatar.0.held == Some(*shape),
            UiAction::Auto => avatar.0.auto,
            UiAction::Mute => voice.muted,
            UiAction::Pause => voice.paused,
            UiAction::View => voice.scene_view,
        };
        let (background, ink) = if selected {
            (LAVENDER, BUTTON_SELECTED_INK)
        } else if *interaction == Interaction::Hovered || *interaction == Interaction::Pressed {
            (BUTTON_HOVER, INK)
        } else {
            (BUTTON_BG, INK)
        };
        if bg.0 != background {
            bg.0 = background;
        }
        for child in children.iter() {
            if let Ok(mut color) = label_colors.get_mut(child) {
                color.0 = ink;
            }
            let label = match action {
                UiAction::Auto => Some(if avatar.0.auto {
                    "Auto idles: on"
                } else {
                    "Auto idles: off"
                }),
                UiAction::Mute => Some(if voice.muted { "Muted" } else { "Mute" }),
                UiAction::Pause => Some(if voice.paused { "Paused" } else { "Pause" }),
                _ => None,
            };
            if let Some(label) = label
                && let Ok(mut text) = label_texts.get_mut(child)
                && text.0 != label
            {
                text.0 = label.into();
            }
        }
    }
}

fn screenshot_system(
    mut commands: Commands,
    mut config: ResMut<ScreenshotConfig>,
    capturing: Query<(), With<Capturing>>,
    mut exit: MessageWriter<AppExit>,
) {
    config.frames += 1;
    if let Some(path) = config.path.clone() {
        if !config.requested {
            if config.frames >= 120 {
                commands
                    .spawn(Screenshot::primary_window())
                    .observe(save_to_disk(path));
                config.requested = true;
                config.wait_after_request = 0;
            }
        } else {
            config.wait_after_request += 1;
            if config.wait_after_request > 4 && capturing.is_empty() {
                exit.write(AppExit::Success);
            }
        }
    }
}
