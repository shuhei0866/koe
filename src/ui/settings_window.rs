use gtk4::prelude::*;
use libadwaita::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::config::{
    AiConfig, AiEngine, ClaudeConfig, Config, DictionaryConfig, HotkeyConfig, HotkeyMode,
    InputConfig, OllamaConfig, OpenAiApiConfig, RecognitionConfig, RecognitionEngine,
    WhisperLocalConfig,
};

/// Known Claude models shown in the dropdown.
const CLAUDE_MODELS: &[&str] = &[
    "claude-sonnet-5-5",
    "claude-sonnet-4-6",
    "claude-opus-4-6",
    "claude-haiku-4-5",
];

/// Dropdown item that reveals the free-form model name entry.
const OTHER_MODEL: &str = "その他";

/// Read the selected model from a ComboRow + custom EntryRow pair.
/// If the selected item is `OTHER_MODEL`, returns the custom entry text.
fn read_model_selection(combo: &libadwaita::ComboRow, custom: &libadwaita::EntryRow) -> String {
    if let Some(item) = combo.selected_item() {
        if let Some(obj) = item.downcast_ref::<gtk4::StringObject>() {
            let val = obj.string();
            if val != OTHER_MODEL {
                return val.to_string();
            }
        }
    }
    custom.text().to_string()
}

/// All widget handles needed to read settings on save.
struct Widgets {
    /// The file the window was filled from; a daemon started here reads it too.
    config_file: std::path::PathBuf,
    input_config: InputConfig,
    // Not editable in the UI yet; carried over so saving keeps it.
    claude_base_url: Option<String>,
    hotkey_mode: libadwaita::ComboRow,
    hotkey_key: libadwaita::EntryRow,
    rec_engine: libadwaita::ComboRow,
    whisper_model_path: libadwaita::EntryRow,
    whisper_lang: libadwaita::EntryRow,
    openai_key_env: libadwaita::EntryRow,
    openai_lang: libadwaita::EntryRow,
    ai_engine: libadwaita::ComboRow,
    claude_key_env: libadwaita::EntryRow,
    claude_model_combo: libadwaita::ComboRow,
    claude_model_custom: libadwaita::EntryRow,
    ollama_host: libadwaita::EntryRow,
    ollama_model_combo: libadwaita::ComboRow,
    ollama_model_custom: libadwaita::EntryRow,
}

impl Widgets {
    fn read_config(&self) -> Config {
        let hotkey_mode = match self.hotkey_mode.selected() {
            0 => HotkeyMode::PushToTalk,
            _ => HotkeyMode::Toggle,
        };
        let rec_engine = match self.rec_engine.selected() {
            0 => RecognitionEngine::WhisperLocal,
            _ => RecognitionEngine::OpenaiApi,
        };
        let ai_engine = match self.ai_engine.selected() {
            0 => AiEngine::Claude,
            1 => AiEngine::Ollama,
            _ => AiEngine::Chatgpt,
        };

        Config {
            hotkey: HotkeyConfig {
                mode: hotkey_mode,
                key: self.hotkey_key.text().to_string(),
            },
            recognition: RecognitionConfig {
                engine: rec_engine,
                whisper_local: Some(WhisperLocalConfig {
                    model_path: self.whisper_model_path.text().to_string(),
                    language: self.whisper_lang.text().to_string(),
                    cpu_model_path: None,
                }),
                openai_api: Some(OpenAiApiConfig {
                    api_key_env: self.openai_key_env.text().to_string(),
                    language: self.openai_lang.text().to_string(),
                    model: crate::config::default_openai_model(),
                }),
            },
            ai: AiConfig {
                engine: ai_engine,
                context_enabled: true,
                claude: Some(ClaudeConfig {
                    api_key_env: self.claude_key_env.text().to_string(),
                    model: read_model_selection(
                        &self.claude_model_combo,
                        &self.claude_model_custom,
                    ),
                    base_url: self.claude_base_url.clone(),
                }),
                ollama: Some(OllamaConfig {
                    host: self.ollama_host.text().to_string(),
                    model: read_model_selection(
                        &self.ollama_model_combo,
                        &self.ollama_model_custom,
                    ),
                }),
            },
            input: self.input_config.clone(),
            dictionaries: DictionaryConfig { paths: vec![] },
            memory: Default::default(),
            feedback: Default::default(),
            history: Default::default(),
            limits: Default::default(),
            vad: Default::default(),
            live: Default::default(),
            meeting: Default::default(),
        }
    }
}

/// Build and show the settings window.
///
/// `setup` is set in the first-run window: it opens on the Recognition page and
/// turns true when the user asks to start Koe.
pub fn build(app: &libadwaita::Application, setup: Option<Rc<Cell<bool>>>) {
    // A file that is not a Koe config is never the place to save to.
    let (config, config_file) =
        Config::load_with_path().unwrap_or_else(|_| (default_config(), Config::config_path()));

    let window = libadwaita::PreferencesWindow::builder()
        .application(app)
        .title("Koeの設定")
        .default_width(700)
        .default_height(600)
        .build();

    // Build pages, collecting widget handles
    let (general_page, hotkey_mode, hotkey_key) = build_general_page(&config);
    let (
        rec_page,
        rec_engine,
        whisper_model_path,
        whisper_lang,
        openai_key_env,
        openai_lang,
        models,
    ) = build_recognition_page(&config, &window, setup);
    let (
        ai_page,
        ai_engine,
        claude_key_env,
        claude_model_combo,
        claude_model_custom,
        ollama_host,
        ollama_model_combo,
        ollama_model_custom,
    ) = build_ai_page(&config, &window);
    super::chatgpt_settings::install(&ai_page, &ai_engine, &rec_engine, &window);

    let (history_page, _history_widgets) = super::history_page::build_history_page(&config);

    window.add(&general_page);
    window.add(&rec_page);
    window.add(&ai_page);
    window.add(&build_mic_test_page());
    window.add(&history_page);
    if crate::models::needs_setup(&config) {
        window.set_visible_page(&rec_page);
    }

    let claude_config = config
        .ai
        .claude
        .clone()
        .unwrap_or_else(default_claude_config);
    let widgets = Rc::new(Widgets {
        config_file,
        input_config: config.input.clone(),
        claude_base_url: claude_config.base_url,
        hotkey_mode,
        hotkey_key,
        rec_engine,
        whisper_model_path,
        whisper_lang,
        openai_key_env,
        openai_lang,
        ai_engine,
        claude_key_env,
        claude_model_combo,
        claude_model_custom,
        ollama_host,
        ollama_model_combo,
        ollama_model_custom,
    });

    // The API key lookup may ask to unlock the keyring, so keep it off the UI thread.
    let claude_ready = Rc::new(Cell::new(true));
    let ai_ready = claude_ready.clone();
    let ai_engine = widgets.ai_engine.clone();
    let widgets_model = widgets.clone();
    let window_model = window.clone();
    models.connect(
        move || save_from_widgets(&widgets_model, Some(&window_model)),
        move || ai_engine.selected() != 0 || ai_ready.get(),
    );
    let key_env = widgets.claude_key_env.text().to_string();
    let (send, receive) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = send.send_blocking(crate::config::resolve_api_key(&key_env).is_ok());
    });
    let models_ai = Rc::downgrade(&models);
    gtk4::glib::spawn_future_local(async move {
        if let (Ok(ready), Some(models)) = (receive.recv().await, models_ai.upgrade()) {
            claude_ready.set(ready);
            models.refresh();
        }
    });

    // Save on window close
    let widgets_close = widgets.clone();
    let window_close = window.clone();
    window.connect_close_request(move |_| {
        // Signal handlers only hold weak references; the window owns the panel.
        let _ = &models;
        save_from_widgets(&widgets_close, Some(&window_close));
        gtk4::glib::Propagation::Proceed
    });

    window.present();
}

fn save_from_widgets(widgets: &Widgets, window: Option<&libadwaita::PreferencesWindow>) -> bool {
    let mut config = widgets.read_config();
    let path = &widgets.config_file;
    // Preserve fields not exposed in the UI (e.g. context_enabled, limits)
    if let Ok(existing) = Config::load_from(path) {
        config = preserve_unexposed_config(config, existing);
    }
    match config.save(path) {
        Ok(()) => {
            // Notify daemon to reload (ignore errors — daemon may not be running)
            let _ = crate::ipc::client::reload_config();
            if let Some(w) = window {
                w.add_toast(libadwaita::Toast::new("設定を保存しました"));
            }
            true
        }
        Err(e) => {
            if let Some(w) = window {
                let msg = format!("{}", e);
                show_error_toast(
                    w,
                    &format!("保存できませんでした: {}", truncate(&msg, 60)),
                    &msg,
                );
            }
            false
        }
    }
}

fn preserve_unexposed_config(mut config: Config, existing: Config) -> Config {
    // base_url has no widget. Preserve the latest file value, including removal,
    // rather than the snapshot taken when the settings window opened.
    if let Some(claude) = config.ai.claude.as_mut() {
        claude.base_url = existing.ai.claude.and_then(|old| old.base_url);
    }
    // Switching an engine keeps the user's local dictionary and pipeline settings.
    config.input = existing.input;
    config.dictionaries = existing.dictionaries;
    config.memory = existing.memory;
    config.feedback = existing.feedback;
    config.history = existing.history;
    config.ai.context_enabled = existing.ai.context_enabled;
    config.limits = existing.limits;
    // The model is not exposed in the UI; keep the configured one.
    if let (Some(new), Some(old)) = (
        config.recognition.openai_api.as_mut(),
        existing.recognition.openai_api,
    ) {
        new.model = old.model;
    }
    // The CPU fallback model is not exposed in the UI either.
    if let (Some(new), Some(old)) = (
        config.recognition.whisper_local.as_mut(),
        existing.recognition.whisper_local.as_ref(),
    ) {
        new.cpu_model_path = old.cpu_model_path.clone();
    }
    config.vad = existing.vad;
    config.live = existing.live;
    config.meeting = existing.meeting;
    config
}

fn default_claude_config() -> ClaudeConfig {
    ClaudeConfig {
        api_key_env: "ANTHROPIC_API_KEY".to_string(),
        model: "claude-sonnet-5-5".to_string(),
        base_url: None,
    }
}

fn default_config() -> Config {
    Config {
        recognition: RecognitionConfig {
            engine: RecognitionEngine::WhisperLocal,
            whisper_local: Some(WhisperLocalConfig {
                model_path: "~/.local/share/koe/models/ggml-large-v3.bin".to_string(),
                language: "ja".to_string(),
                cpu_model_path: None,
            }),
            openai_api: Some(OpenAiApiConfig {
                api_key_env: "OPENAI_API_KEY".to_string(),
                language: "ja".to_string(),
                model: crate::config::default_openai_model(),
            }),
        },
        ai: AiConfig {
            engine: AiEngine::Claude,
            context_enabled: true,
            claude: Some(default_claude_config()),
            ollama: Some(OllamaConfig {
                host: "http://localhost:11434".to_string(),
                model: "qwen2.5:14b".to_string(),
            }),
        },
        hotkey: HotkeyConfig {
            mode: HotkeyMode::PushToTalk,
            key: crate::config::DEFAULT_HOTKEY_KEY.to_string(),
        },
        input: InputConfig {
            method: "direct_type".to_string(),
            ..Default::default()
        },
        dictionaries: DictionaryConfig { paths: vec![] },
        memory: Default::default(),
        feedback: Default::default(),
        history: Default::default(),
        limits: Default::default(),
        vad: Default::default(),
        live: Default::default(),
        meeting: Default::default(),
    }
}

// ─── General Settings Page ──────────────────────────────────────────────────

fn build_general_page(
    config: &Config,
) -> (
    libadwaita::PreferencesPage,
    libadwaita::ComboRow,
    libadwaita::EntryRow,
) {
    let page = libadwaita::PreferencesPage::builder()
        .title("一般")
        .icon_name("preferences-system-symbolic")
        .build();

    // Hotkey group
    let hotkey_group = libadwaita::PreferencesGroup::builder()
        .title("録音キー")
        .build();
    if crate::portal::is_wayland() {
        hotkey_group.set_description(Some(
            "登録済みのキーは、GNOMEの「設定」→「キーボード」→「ショートカットの表示とカスタマイズ」で変えます",
        ));
    }

    let mode_row = libadwaita::ComboRow::builder()
        .title("録音のしかた")
        .build();
    let mode_list = gtk4::StringList::new(&["押している間だけ録音", "押すたびに開始・停止"]);
    mode_row.set_model(Some(&mode_list));
    mode_row.set_selected(match config.hotkey.mode {
        HotkeyMode::PushToTalk => 0,
        HotkeyMode::Toggle => 1,
    });
    hotkey_group.add(&mode_row);

    let key_row = libadwaita::EntryRow::builder()
        .title("キー")
        .text(&config.hotkey.key)
        .build();
    hotkey_group.add(&key_row);
    page.add(&hotkey_group);

    // Autostart group
    let autostart_group = libadwaita::PreferencesGroup::builder()
        .title("起動")
        .build();

    let autostart_row = libadwaita::SwitchRow::builder()
        .title("ログイン時に起動")
        .build();

    autostart_row.set_active(autostart_desktop_path().exists());

    autostart_row.connect_active_notify(move |row| {
        if row.is_active() {
            let _ = create_autostart_entry();
        } else {
            let _ = remove_autostart_entry();
        }
    });

    autostart_group.add(&autostart_row);
    page.add(&autostart_group);

    // Info about save behavior
    let info_group = libadwaita::PreferencesGroup::builder().build();
    let info_row = libadwaita::ActionRow::builder()
        .title("設定は、このウィンドウを閉じると保存されます")
        .css_classes(vec!["dim-label".to_string()])
        .build();
    info_group.add(&info_row);
    page.add(&info_group);

    (page, mode_row, key_row)
}

// ─── Recognition Settings Page ──────────────────────────────────────────────

#[allow(clippy::type_complexity)]
fn build_recognition_page(
    config: &Config,
    window: &libadwaita::PreferencesWindow,
    setup: Option<Rc<Cell<bool>>>,
) -> (
    libadwaita::PreferencesPage,
    libadwaita::ComboRow,
    libadwaita::EntryRow,
    libadwaita::EntryRow,
    libadwaita::EntryRow,
    libadwaita::EntryRow,
    Rc<super::model_settings::Panel>,
) {
    let page = libadwaita::PreferencesPage::builder()
        .title("音声認識")
        .icon_name("audio-input-microphone-symbolic")
        .build();

    let engine_group = libadwaita::PreferencesGroup::builder()
        .title("認識の基本設定")
        .build();

    let engine_row = libadwaita::ComboRow::builder()
        .title("認識エンジン")
        .build();
    let engine_list = gtk4::StringList::new(&["Whisper（このPC）", "OpenAI API"]);
    engine_row.set_model(Some(&engine_list));
    let current_engine = match config.recognition.engine {
        RecognitionEngine::WhisperLocal => 0,
        RecognitionEngine::OpenaiApi => 1,
    };
    engine_row.set_selected(current_engine);
    engine_group.add(&engine_row);

    // Whisper Local settings
    let wl = config
        .recognition
        .whisper_local
        .clone()
        .unwrap_or(WhisperLocalConfig {
            model_path: "~/.local/share/koe/models/ggml-large-v3.bin".to_string(),
            language: "ja".to_string(),
            cpu_model_path: None,
        });

    let model_path_row = libadwaita::EntryRow::builder()
        .title("モデルファイルの場所")
        .text(&wl.model_path)
        .build();
    let whisper_lang_row = libadwaita::EntryRow::builder()
        .title("言語")
        .text(&wl.language)
        .build();

    engine_group.add(&whisper_lang_row);

    // The model comes first: without it, nothing else on this page matters.
    let models = super::model_settings::Panel::new(window, &engine_row, &model_path_row, setup);
    page.add(&models.status_group);
    page.add(&models.model_group);
    page.add(&engine_group);

    // OpenAI API settings
    let openai_group = libadwaita::PreferencesGroup::builder()
        .title("OpenAI API")
        .build();

    let oa = config
        .recognition
        .openai_api
        .clone()
        .unwrap_or(OpenAiApiConfig {
            api_key_env: "OPENAI_API_KEY".to_string(),
            language: "ja".to_string(),
            model: crate::config::default_openai_model(),
        });

    let openai_key_row = libadwaita::EntryRow::builder()
        .title("APIキーの環境変数名")
        .text(&oa.api_key_env)
        .build();
    let openai_lang_row = libadwaita::EntryRow::builder()
        .title("言語")
        .text(&oa.language)
        .build();

    openai_group.add(&openai_key_row);
    openai_group.add(&openai_lang_row);
    page.add(&openai_group);

    // Toggle visibility based on engine
    let whisper_lang_clone = whisper_lang_row.clone();
    let openai_group_clone = openai_group.clone();
    let update_visibility = move |selected: u32| {
        whisper_lang_clone.set_visible(selected == 0);
        openai_group_clone.set_visible(selected == 1);
    };
    update_visibility(current_engine);

    engine_row.connect_selected_notify(move |row| {
        update_visibility(row.selected());
    });

    (
        page,
        engine_row,
        model_path_row,
        whisper_lang_row,
        openai_key_row,
        openai_lang_row,
        models,
    )
}

// ─── AI Settings Page ───────────────────────────────────────────────────────

fn build_ai_page(
    config: &Config,
    window: &libadwaita::PreferencesWindow,
) -> (
    libadwaita::PreferencesPage,
    libadwaita::ComboRow,
    libadwaita::EntryRow,
    libadwaita::ComboRow,
    libadwaita::EntryRow,
    libadwaita::EntryRow,
    libadwaita::ComboRow,
    libadwaita::EntryRow,
) {
    let page = libadwaita::PreferencesPage::builder()
        .title("AI")
        .icon_name("applications-science-symbolic")
        .build();

    let engine_group = libadwaita::PreferencesGroup::builder()
        .title("文章を整えるAI")
        .build();

    let engine_row = libadwaita::ComboRow::builder().title("AI").build();
    let engine_list = gtk4::StringList::new(&["Claude", "Ollama", "ChatGPT"]);
    engine_row.set_model(Some(&engine_list));
    let current_engine = match config.ai.engine {
        AiEngine::Claude => 0,
        AiEngine::Ollama => 1,
        AiEngine::Chatgpt => 2,
    };
    engine_row.set_selected(current_engine);
    engine_group.add(&engine_row);
    page.add(&engine_group);

    // ── Claude settings ──

    let claude_group = libadwaita::PreferencesGroup::builder()
        .title("Claude")
        .build();

    let cc = config
        .ai
        .claude
        .clone()
        .unwrap_or_else(default_claude_config);

    let claude_key_row = libadwaita::EntryRow::builder()
        .title("APIキーの環境変数名")
        .text(&cc.api_key_env)
        .build();

    // Model dropdown: known models + "Other"
    let is_known_claude = CLAUDE_MODELS.contains(&cc.model.as_str());
    let mut claude_items: Vec<&str> = CLAUDE_MODELS.to_vec();
    claude_items.push(OTHER_MODEL);
    let claude_model_list = gtk4::StringList::new(&claude_items);

    let claude_model_combo = libadwaita::ComboRow::builder()
        .title("モデル")
        .model(&claude_model_list)
        .build();

    if is_known_claude {
        let idx = CLAUDE_MODELS
            .iter()
            .position(|&m| m == cc.model)
            .unwrap_or(0);
        claude_model_combo.set_selected(idx as u32);
    } else {
        claude_model_combo.set_selected(CLAUDE_MODELS.len() as u32); // "Other"
    }

    let claude_model_custom = libadwaita::EntryRow::builder()
        .title("モデル名")
        .text(if is_known_claude { "" } else { &cc.model })
        .build();
    claude_model_custom.set_visible(!is_known_claude);

    let custom_vis = claude_model_custom.clone();
    let other_idx = CLAUDE_MODELS.len() as u32;
    claude_model_combo.connect_selected_notify(move |combo| {
        custom_vis.set_visible(combo.selected() == other_idx);
    });

    claude_group.add(&claude_key_row);
    claude_group.add(&claude_model_combo);
    claude_group.add(&claude_model_custom);

    // Test Connection button for Claude
    let test_claude_row = libadwaita::ActionRow::builder()
        .title("接続を確認")
        .subtitle("短い文を送り、APIキーとモデルが使えるか確かめます")
        .activatable(true)
        .build();
    let test_icon = gtk4::Image::from_icon_name("network-transmit-receive-symbolic");
    test_claude_row.add_suffix(&test_icon);

    let window_for_claude_test = window.clone();
    let claude_key_for_test = claude_key_row.clone();
    let claude_combo_for_test = claude_model_combo.clone();
    let claude_custom_for_test = claude_model_custom.clone();
    test_claude_row.connect_activated(move |row| {
        let claude_config = ClaudeConfig {
            api_key_env: claude_key_for_test.text().to_string(),
            model: read_model_selection(&claude_combo_for_test, &claude_custom_for_test),
            ..cc.clone()
        };

        row.set_subtitle("確認しています…");
        let row_clone = row.clone();
        let window = window_for_claude_test.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(test_claude_api(&claude_config));
        });

        gtk4::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            match rx.try_recv() {
                Ok(Ok(response)) => {
                    row_clone.set_subtitle("接続できました");
                    window.add_toast(libadwaita::Toast::new(&format!(
                        "Claudeから返事がありました: {}",
                        response
                    )));
                    gtk4::glib::ControlFlow::Break
                }
                Ok(Err(e)) => {
                    let short = format!("Claude: {}", truncate(&e, 60));
                    row_clone.set_subtitle(&format!("接続できませんでした: {}", truncate(&e, 80)));
                    show_error_toast(&window, &short, &e);
                    gtk4::glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => gtk4::glib::ControlFlow::Continue,
                Err(_) => gtk4::glib::ControlFlow::Break,
            }
        });
    });

    claude_group.add(&test_claude_row);
    page.add(&claude_group);

    // ── Ollama settings ──

    let ollama_group = libadwaita::PreferencesGroup::builder()
        .title("Ollama")
        .build();

    let ol = config.ai.ollama.clone().unwrap_or(OllamaConfig {
        host: "http://localhost:11434".to_string(),
        model: "qwen2.5:14b".to_string(),
    });

    let ollama_host_row = libadwaita::EntryRow::builder()
        .title("接続先のURL")
        .text(&ol.host)
        .build();

    // Model dropdown: start with current model + "Other", fetch list in background
    let ollama_model_list = gtk4::StringList::new(&[ol.model.as_str(), OTHER_MODEL]);
    let ollama_model_combo = libadwaita::ComboRow::builder()
        .title("モデル")
        .model(&ollama_model_list)
        .build();
    ollama_model_combo.set_selected(0);

    let ollama_model_custom = libadwaita::EntryRow::builder().title("モデル名").build();
    ollama_model_custom.set_visible(false);

    let custom_vis = ollama_model_custom.clone();
    ollama_model_combo.connect_selected_notify(move |combo| {
        let is_other = combo
            .selected_item()
            .and_then(|item| {
                item.downcast_ref::<gtk4::StringObject>()
                    .map(|s| s.string())
            })
            .is_some_and(|s| s == OTHER_MODEL);
        custom_vis.set_visible(is_other);
    });

    // Fetch installed Ollama models in the background
    {
        let host = ol.host.clone();
        let current_model = ol.model.clone();
        let list = ollama_model_list.clone();
        let combo = ollama_model_combo.clone();
        let custom_entry = ollama_model_custom.clone();

        let (tx, rx) = std::sync::mpsc::channel::<Vec<String>>();
        std::thread::spawn(move || {
            if let Ok(models) = fetch_ollama_models(&host) {
                let _ = tx.send(models);
            }
        });

        gtk4::glib::timeout_add_local(std::time::Duration::from_millis(200), move || {
            match rx.try_recv() {
                Ok(models) => {
                    while list.n_items() > 0 {
                        list.remove(0);
                    }
                    for m in &models {
                        list.append(m);
                    }
                    list.append(OTHER_MODEL);
                    if let Some(idx) = models.iter().position(|m| *m == current_model) {
                        combo.set_selected(idx as u32);
                    } else {
                        // Current model not in fetched list: fall back to "Other"
                        // and pre-populate the custom entry so the model name is preserved.
                        combo.set_selected(models.len() as u32); // "Other"
                        custom_entry.set_text(&current_model);
                    }
                    gtk4::glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => gtk4::glib::ControlFlow::Continue,
                Err(_) => gtk4::glib::ControlFlow::Break,
            }
        });
    }

    // Test Connection button for Ollama
    let test_ollama_row = libadwaita::ActionRow::builder()
        .title("接続を確認")
        .subtitle("短い文を送り、Ollamaとモデルが使えるか確かめます")
        .activatable(true)
        .build();
    let test_icon = gtk4::Image::from_icon_name("network-transmit-receive-symbolic");
    test_ollama_row.add_suffix(&test_icon);

    let window_for_ollama_test = window.clone();
    let ollama_host_for_test = ollama_host_row.clone();
    let ollama_combo_for_test = ollama_model_combo.clone();
    let ollama_custom_for_test = ollama_model_custom.clone();
    test_ollama_row.connect_activated(move |row| {
        let host = ollama_host_for_test.text().to_string();
        let model = read_model_selection(&ollama_combo_for_test, &ollama_custom_for_test);

        row.set_subtitle("確認しています…");
        let row_clone = row.clone();
        let window = window_for_ollama_test.clone();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(test_ollama_api(&host, &model));
        });

        gtk4::glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            match rx.try_recv() {
                Ok(Ok(response)) => {
                    row_clone.set_subtitle("接続できました");
                    window.add_toast(libadwaita::Toast::new(&format!(
                        "Ollamaから返事がありました: {}",
                        response
                    )));
                    gtk4::glib::ControlFlow::Break
                }
                Ok(Err(e)) => {
                    let short = format!("Ollama: {}", truncate(&e, 60));
                    row_clone.set_subtitle(&format!("接続できませんでした: {}", truncate(&e, 80)));
                    show_error_toast(&window, &short, &e);
                    gtk4::glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => gtk4::glib::ControlFlow::Continue,
                Err(_) => gtk4::glib::ControlFlow::Break,
            }
        });
    });

    ollama_group.add(&ollama_host_row);
    ollama_group.add(&ollama_model_combo);
    ollama_group.add(&ollama_model_custom);
    ollama_group.add(&test_ollama_row);
    page.add(&ollama_group);

    // Toggle visibility
    let claude_group_clone = claude_group.clone();
    let ollama_group_clone = ollama_group.clone();
    let update_visibility = move |selected: u32| {
        claude_group_clone.set_visible(selected == 0);
        ollama_group_clone.set_visible(selected == 1);
    };
    update_visibility(current_engine);

    engine_row.connect_selected_notify(move |row| {
        update_visibility(row.selected());
    });

    (
        page,
        engine_row,
        claude_key_row,
        claude_model_combo,
        claude_model_custom,
        ollama_host_row,
        ollama_model_combo,
        ollama_model_custom,
    )
}

// ─── API Test Functions ─────────────────────────────────────────────────────

fn test_claude_api(config: &ClaudeConfig) -> Result<String, String> {
    let endpoint = crate::ai::claude::messages_url(config).map_err(|e| e.to_string())?;
    let api_key = crate::config::resolve_api_key(&config.api_key_env).map_err(|e| e.to_string())?;

    crate::ai::claude::test_connectivity(&endpoint, &api_key, &config.model)
        .map(|text| truncate(&text, 60).to_string())
        .map_err(|e| e.to_string())
}

fn test_ollama_api(host: &str, model: &str) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {}", e))?;

    let url = format!("{}/api/generate", host.trim_end_matches('/'));

    let body = serde_json::json!({
        "model": model,
        "prompt": "Reply with exactly: OK",
        "stream": false,
        "options": { "num_predict": 16 }
    });

    let response = client
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| format!("Request failed: {}", e))?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        return Err(format!("API error ({}): {}", status, truncate(&body, 100)));
    }

    let resp: serde_json::Value = response
        .json()
        .map_err(|e| format!("Invalid response: {}", e))?;

    let text = resp["response"].as_str().unwrap_or("(no response)");

    Ok(truncate(text, 60).to_string())
}

fn fetch_ollama_models(host: &str) -> Result<Vec<String>, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;

    let url = format!("{}/api/tags", host.trim_end_matches('/'));
    let resp: serde_json::Value = client
        .get(&url)
        .send()
        .map_err(|e| e.to_string())?
        .json()
        .map_err(|e| e.to_string())?;

    Ok(resp["models"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default())
}

/// Show an error toast with a "Copy" button that copies the full error to clipboard.
fn show_error_toast(window: &libadwaita::PreferencesWindow, short_msg: &str, full_msg: &str) {
    let toast = libadwaita::Toast::builder()
        .title(short_msg)
        .button_label("エラーをコピー")
        .timeout(0) // stay until dismissed
        .build();

    let full_msg = full_msg.to_string();
    let display = gtk4::prelude::WidgetExt::display(window);
    toast.connect_button_clicked(move |_| {
        let clipboard = display.clipboard();
        clipboard.set_text(&full_msg);
    });

    window.add_toast(toast);
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        s
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        &s[..end]
    }
}

// ─── Mic Test Page ──────────────────────────────────────────────────────────

fn build_mic_test_page() -> libadwaita::PreferencesPage {
    let page = libadwaita::PreferencesPage::builder()
        .title("マイクテスト")
        .icon_name("audio-input-microphone-symbolic")
        .build();

    let group = libadwaita::PreferencesGroup::builder()
        .title("入力デバイス")
        .build();

    let device_row = libadwaita::ComboRow::builder()
        .title("デバイス")
        .subtitle("録音に使うマイク")
        .build();

    let devices = crate::audio::list_input_devices().unwrap_or_default();
    let device_names: Vec<&str> = devices.iter().map(|s| s.as_str()).collect();
    let device_list = gtk4::StringList::new(&device_names);
    device_row.set_model(Some(&device_list));
    group.add(&device_row);

    // Level meter
    let level_group = libadwaita::PreferencesGroup::builder()
        .title("マイクの音量")
        .build();

    let level_bar = gtk4::LevelBar::builder()
        .min_value(0.0)
        .max_value(1.0)
        .value(0.0)
        .build();
    level_bar.set_margin_start(12);
    level_bar.set_margin_end(12);
    level_bar.set_margin_top(8);
    level_bar.set_margin_bottom(8);

    let test_row = libadwaita::ActionRow::builder()
        .title("録音してみる")
        .subtitle("押して話すと、音量を確かめられます")
        .activatable(true)
        .build();

    let level_bar_clone = level_bar.clone();
    let recording = Rc::new(RefCell::new(false));
    let recorder = Rc::new(RefCell::new(crate::audio::AudioRecorder::new().ok()));

    let recording_clone = recording.clone();
    let recorder_clone = recorder.clone();
    test_row.connect_activated(move |row| {
        let mut is_rec = recording_clone.borrow_mut();
        let mut rec = recorder_clone.borrow_mut();
        if *is_rec {
            if let Some(ref mut r) = *rec {
                if let Ok(audio_data) = r.stop() {
                    let peak = audio_data
                        .samples
                        .iter()
                        .map(|s| s.abs())
                        .fold(0.0f32, f32::max);
                    level_bar_clone.set_value(peak as f64);
                }
            }
            row.set_subtitle("押して話すと、音量を確かめられます");
            *is_rec = false;
        } else {
            if let Some(ref mut r) = *rec {
                if r.start().is_err() {
                    return;
                }
            }
            row.set_subtitle("録音中です。もう一度押すと止まります");
            *is_rec = true;
        }
    });

    level_group.add(&test_row);

    let level_action_row = libadwaita::ActionRow::builder().title("音量").build();
    level_action_row.add_suffix(&level_bar);
    level_group.add(&level_action_row);

    page.add(&group);
    page.add(&level_group);
    page
}

// ─── Autostart helpers ──────────────────────────────────────────────────────

fn autostart_desktop_path() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("~/.config"))
        .join("autostart/koe.desktop")
}

fn create_autostart_entry() -> anyhow::Result<()> {
    let path = autostart_desktop_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let local_bin = dirs::home_dir().unwrap_or_default().join(".local/bin/koe");
    let exe = if local_bin.exists() {
        local_bin
    } else {
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("koe"))
    };
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=koe\nExec={}\nX-GNOME-Autostart-enabled=true\n",
        exe.display()
    );
    std::fs::write(&path, content)?;
    Ok(())
}

fn remove_autostart_entry() -> anyhow::Result<()> {
    let path = autostart_desktop_path();
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

#[cfg(test)]
mod base_url_save_tests {
    use super::*;

    #[test]
    fn selecting_chatgpt_keeps_local_pipeline_settings() {
        let mut edited = default_config();
        edited.ai.engine = AiEngine::Chatgpt;
        let mut existing = default_config();
        existing.dictionaries.paths.push("custom-terms.toml".into());
        existing.history.enabled = false;
        existing.feedback.sound_enabled = false;
        let merged = preserve_unexposed_config(edited, existing);
        assert_eq!(merged.ai.engine, AiEngine::Chatgpt);
        assert_eq!(merged.dictionaries.paths, ["custom-terms.toml"]);
        assert!(!merged.history.enabled);
        assert!(!merged.feedback.sound_enabled);
    }

    #[test]
    fn saving_keeps_cpu_fallback_model() {
        let edited = default_config();
        let mut existing = default_config();
        existing
            .recognition
            .whisper_local
            .as_mut()
            .unwrap()
            .cpu_model_path = Some("~/models/ggml-medium-q5_0.bin".into());
        let merged = preserve_unexposed_config(edited, existing);
        assert_eq!(
            merged
                .recognition
                .whisper_local
                .unwrap()
                .cpu_model_path
                .as_deref(),
            Some("~/models/ggml-medium-q5_0.bin")
        );
    }

    #[test]
    fn saving_preserves_latest_file_base_url_and_widget_edits() {
        for (snapshot, latest) in [
            (None, Some("https://new.example")),
            (Some("https://old.example"), Some("https://new.example")),
            (Some("https://old.example"), None),
        ] {
            let mut widgets_config = default_config();
            let claude = widgets_config.ai.claude.as_mut().unwrap();
            claude.base_url = snapshot.map(String::from);
            claude.model = "model-from-widget".into();
            claude.api_key_env = "KEY_FROM_WIDGET".into();
            let mut file_config = default_config();
            file_config.ai.claude.as_mut().unwrap().base_url = latest.map(String::from);

            let path = std::env::temp_dir()
                .join(format!("koe-base-url-save-{}.toml", uuid::Uuid::new_v4()));
            file_config.save(&path).unwrap();
            let merged =
                preserve_unexposed_config(widgets_config, Config::load_from(&path).unwrap());
            merged.save(&path).unwrap();
            let saved = Config::load_from(&path).unwrap().ai.claude.unwrap();
            std::fs::remove_file(path).unwrap();

            assert_eq!(saved.base_url.as_deref(), latest);
            assert_eq!(saved.model, "model-from-widget");
            assert_eq!(saved.api_key_env, "KEY_FROM_WIDGET");
        }
    }
}
