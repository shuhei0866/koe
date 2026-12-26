//! Speech model section of the Recognition page: shows which model is in use,
//! downloads the ones Koe knows, and starts Koe once a model is ready.
//!
//! The `Model path` entry stays the single source of truth for the setting.
//! The radio buttons only write a known path into it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use libadwaita::prelude::*;
use tokio::sync::watch;

use crate::models::{self, DownloadError, FileState, ModelFile, Progress};
use crate::recognition::whisper_local::{default_gpu, GpuInfo};

struct Model {
    file: &'static ModelFile,
    title: &'static str,
    note: &'static str,
}

const HIGH_ACCURACY: usize = 0;
const LIGHTWEIGHT: usize = 1;
const MODELS: [Model; 2] = [
    Model {
        file: &models::HIGH_ACCURACY,
        title: "高精度",
        note: "GPUのあるPC向け（GPUが無いPCでは遅い）・large-v3",
    },
    Model {
        file: &models::LIGHTWEIGHT,
        title: "軽量",
        note: "GPUの無いPC向け・large-v3-turbo 量子化版",
    },
];

/// Loading a large model from a slow disk takes a while.
const START_TIMEOUT: Duration = Duration::from_secs(120);

const CSS: &str = "
.koe-badge { border: 1px solid alpha(currentColor, 0.4); border-radius: 99px; padding: 0 8px; }
";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Gpu {
    Checking,
    Found(GpuInfo),
    NotFound,
}

struct Row {
    row: libadwaita::PreferencesRow,
    radio: gtk4::CheckButton,
    badge: gtk4::Label,
    recommended: gtk4::Label,
    problem: gtk4::Label,
    progress: gtk4::Box,
    bar: gtk4::ProgressBar,
    amount: gtk4::Label,
    remaining: gtk4::Label,
    discard: gtk4::Button,
    action: gtk4::Button,
}

struct Job {
    model: usize,
    started: Option<(Instant, u64)>,
    progress: Progress,
    cancel: watch::Sender<bool>,
}

enum Launch {
    NotStarted,
    Starting,
    Failed,
}

enum Message {
    Progress(Progress),
    Finished(Result<(), DownloadError>),
}

type Save = Box<dyn Fn() -> bool>;

pub struct Panel {
    pub status_group: libadwaita::PreferencesGroup,
    pub model_group: libadwaita::PreferencesGroup,
    window: gtk4::glib::WeakRef<libadwaita::PreferencesWindow>,
    engine: libadwaita::ComboRow,
    path: libadwaita::EntryRow,
    /// The path in config.toml, which the running daemon uses.
    saved_path: RefCell<String>,
    status: libadwaita::ActionRow,
    status_icon: gtk4::Image,
    start: gtk4::Button,
    gpu_label: gtk4::Label,
    disk_label: gtk4::Label,
    custom: libadwaita::ExpanderRow,
    rows: Vec<Row>,
    gpu: Cell<Gpu>,
    job: RefCell<Option<Job>>,
    error: RefCell<Option<(usize, DownloadError)>>,
    launch: RefCell<Launch>,
    ai_ready: RefCell<Box<dyn Fn() -> bool>>,
    save: RefCell<Option<Save>>,
    /// Set in the first-run window, where closing it hands over to the daemon.
    setup: Option<Rc<Cell<bool>>>,
    rendering: Cell<bool>,
}

impl Panel {
    pub fn new(
        window: &libadwaita::PreferencesWindow,
        engine: &libadwaita::ComboRow,
        path: &libadwaita::EntryRow,
        setup: Option<Rc<Cell<bool>>>,
    ) -> Rc<Self> {
        let provider = gtk4::CssProvider::new();
        provider.load_from_data(CSS);
        gtk4::style_context_add_provider_for_display(
            &gtk4::prelude::WidgetExt::display(window),
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );

        let status_group = libadwaita::PreferencesGroup::new();
        let status = libadwaita::ActionRow::builder()
            .use_markup(false)
            .activatable(false)
            .build();
        let status_icon = gtk4::Image::new();
        status.add_prefix(&status_icon);
        let start = gtk4::Button::builder()
            .label("Koeを開始")
            .valign(gtk4::Align::Center)
            .css_classes(["suggested-action"])
            .build();
        status.add_suffix(&start);
        status_group.add(&status);

        let model_group = libadwaita::PreferencesGroup::builder()
            .title("音声認識モデル")
            .build();
        let gpu_label = caption("GPU: 確認中");
        let disk_label = caption("");
        let environment = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        environment.append(&gpu_label);
        environment.append(&disk_label);
        model_group.set_header_suffix(Some(&environment));

        let rows: Vec<Row> = MODELS.iter().map(Row::new).collect();
        rows[LIGHTWEIGHT]
            .radio
            .set_group(Some(&rows[HIGH_ACCURACY].radio));
        for row in &rows {
            model_group.add(&row.row);
        }

        let custom = libadwaita::ExpanderRow::builder()
            .title("自分で用意したモデルファイルを指定")
            .use_markup(false)
            .build();
        let browse = gtk4::Button::builder()
            .label("参照…")
            .valign(gtk4::Align::Center)
            .build();
        path.add_suffix(&browse);
        custom.add_row(path);
        model_group.add(&custom);

        let source = caption(
            "ダウンロード元: Hugging Face（無音除去用の0.9 MBも一緒に入ります）。声はこのPCの中で文字にします。",
        );
        source.set_wrap(true);
        source.set_xalign(0.0);
        source.set_margin_top(8);
        model_group.add(&source);

        let panel = Rc::new(Self {
            status_group,
            model_group,
            window: window.downgrade(),
            engine: engine.clone(),
            path: path.clone(),
            saved_path: RefCell::new(path.text().to_string()),
            status,
            status_icon,
            start,
            gpu_label,
            disk_label,
            custom,
            rows,
            gpu: Cell::new(Gpu::Checking),
            job: RefCell::new(None),
            error: RefCell::new(None),
            launch: RefCell::new(Launch::NotStarted),
            ai_ready: RefCell::new(Box::new(|| true)),
            save: RefCell::new(None),
            setup,
            rendering: Cell::new(false),
        });
        panel.connect_signals(&browse);
        panel.detect_gpu();
        panel.render();
        if panel.selected().is_none() {
            panel.custom.set_expanded(true);
        }
        panel
    }

    /// Hook up what the rest of the settings window provides.
    pub fn connect(
        self: &Rc<Self>,
        save: impl Fn() -> bool + 'static,
        ai_ready: impl Fn() -> bool + 'static,
    ) {
        self.save.replace(Some(Box::new(save)));
        *self.ai_ready.borrow_mut() = Box::new(ai_ready);
        self.render();
    }

    /// Show changes made elsewhere in the window.
    pub fn refresh(&self) {
        self.render();
    }

    fn connect_signals(self: &Rc<Self>, browse: &gtk4::Button) {
        let weak = Rc::downgrade(self);
        self.engine.connect_selected_notify(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.path.connect_changed(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.render();
            }
        });
        let weak = Rc::downgrade(self);
        self.start.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.start_koe();
            }
        });
        let weak = Rc::downgrade(self);
        browse.connect_clicked(move |_| {
            if let Some(panel) = weak.upgrade() {
                panel.browse();
            }
        });
        for (index, row) in self.rows.iter().enumerate() {
            let weak = Rc::downgrade(self);
            row.radio.connect_toggled(move |radio| {
                let Some(panel) = weak.upgrade() else { return };
                if radio.is_active() && !panel.rendering.get() {
                    panel.path.set_text(&MODELS[index].file.config_path());
                }
            });
            let weak = Rc::downgrade(self);
            row.action.connect_clicked(move |_| {
                let Some(panel) = weak.upgrade() else { return };
                let running = panel.job.borrow().as_ref().map(|job| job.model);
                if running == Some(index) {
                    if let Some(job) = panel.job.borrow().as_ref() {
                        let _ = job.cancel.send(true);
                    }
                } else if running.is_none() {
                    panel.download(index);
                }
            });
            let weak = Rc::downgrade(self);
            row.discard.connect_clicked(move |_| {
                let Some(panel) = weak.upgrade() else { return };
                let result = MODELS[index].file.discard_partial();
                panel
                    .error
                    .replace(result.err().map(|error| (index, error)));
                panel.render();
            });
        }
    }

    /// The known model the path entry points to.
    fn selected(&self) -> Option<usize> {
        let path = self.path.text();
        MODELS.iter().position(|model| model.file.is_at(&path))
    }

    fn is_pending(&self) -> bool {
        *self.saved_path.borrow() != self.path.text() && daemon_is_running()
    }

    fn detect_gpu(self: &Rc<Self>) {
        let (send, receive) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = send.send_blocking(default_gpu());
        });
        let weak = Rc::downgrade(self);
        gtk4::glib::spawn_future_local(async move {
            let found = receive.recv().await.ok().flatten();
            if let Some(panel) = weak.upgrade() {
                panel.gpu.set(found.map_or(Gpu::NotFound, Gpu::Found));
                panel.render();
            }
        });
    }

    fn browse(self: &Rc<Self>) {
        let dialog = gtk4::FileChooserNative::new(
            Some("モデルファイルを選ぶ"),
            self.window.upgrade().as_ref(),
            gtk4::FileChooserAction::Open,
            Some("選ぶ"),
            Some("キャンセル"),
        );
        let filter = gtk4::FileFilter::new();
        filter.set_name(Some("whisper.cpp のモデル（.bin）"));
        filter.add_pattern("*.bin");
        dialog.add_filter(&filter);
        let weak = Rc::downgrade(self);
        // The closure keeps the dialog alive until the user answers.
        let keep = RefCell::new(Some(dialog.clone()));
        dialog.connect_response(move |dialog, response| {
            if response == gtk4::ResponseType::Accept {
                let path = dialog.file().and_then(|file| file.path());
                if let (Some(panel), Some(path)) = (weak.upgrade(), path) {
                    panel.path.set_text(&path.to_string_lossy());
                }
            }
            keep.take();
        });
        dialog.show();
    }

    fn download(self: &Rc<Self>, index: usize) {
        let (cancel, cancelled) = watch::channel(false);
        self.error.replace(None);
        self.job.replace(Some(Job {
            model: index,
            started: None,
            progress: Progress::Receiving(0),
            cancel,
        }));
        self.render();

        let (send, receive) = async_channel::unbounded();
        std::thread::spawn(move || {
            let progress = send.clone();
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(DownloadError::from)
                .and_then(|runtime| {
                    runtime.block_on(models::install(
                        MODELS[index].file,
                        cancelled,
                        move |update| {
                            let _ = progress.try_send(Message::Progress(update));
                        },
                    ))
                });
            let _ = send.send_blocking(Message::Finished(result));
        });

        let weak = Rc::downgrade(self);
        gtk4::glib::spawn_future_local(async move {
            while let Ok(message) = receive.recv().await {
                let Some(panel) = weak.upgrade() else { return };
                match message {
                    Message::Progress(progress) => panel.advance(progress),
                    Message::Finished(result) => {
                        panel.finish(index, result);
                        return;
                    }
                }
            }
        });
    }

    fn advance(&self, progress: Progress) {
        if let Some(job) = self.job.borrow_mut().as_mut() {
            job.progress = progress;
            if let (None, Progress::Receiving(received)) = (job.started, progress) {
                job.started = Some((Instant::now(), received));
            }
        }
        if progress == Progress::Verifying {
            self.render();
        } else {
            self.render_progress();
        }
    }

    fn finish(self: &Rc<Self>, index: usize, result: Result<(), DownloadError>) {
        self.job.replace(None);
        match result {
            Ok(()) => {
                // Keep the current choice when it works; the user can switch.
                if !models::exists(&self.path.text()) {
                    self.path.set_text(&MODELS[index].file.config_path());
                }
                // Without a daemon to reload, saving now costs nothing and
                // survives a crash or logout.
                if !daemon_is_running() {
                    self.save();
                }
            }
            Err(DownloadError::Cancelled) => {}
            Err(error) => {
                if let Some(detail) = error.detail() {
                    tracing::warn!("Model download failed: {error}: {detail}");
                }
                self.error.replace(Some((index, error)));
            }
        }
        self.render();
    }

    fn save(&self) -> bool {
        let saved = self.save.borrow().as_ref().is_some_and(|save| save());
        if saved {
            self.saved_path.replace(self.path.text().to_string());
        }
        saved
    }

    fn start_koe(self: &Rc<Self>) {
        if !self.save() {
            return;
        }
        if let Some(start) = &self.setup {
            start.set(true);
            if let Some(window) = self.window.upgrade() {
                window.close();
            }
            return;
        }

        use std::os::unix::process::CommandExt;
        let child = std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe)
                .stdin(std::process::Stdio::null())
                // Ctrl-C in the terminal that opened the settings must not stop Koe.
                .process_group(0)
                .spawn()
        });
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                tracing::error!("Failed to start koe: {e}");
                self.launch.replace(Launch::Failed);
                self.render();
                return;
            }
        };
        self.launch.replace(Launch::Starting);
        self.render();

        let weak = Rc::downgrade(self);
        let started = Instant::now();
        gtk4::glib::timeout_add_local(Duration::from_millis(500), move || {
            let Some(panel) = weak.upgrade() else {
                return gtk4::glib::ControlFlow::Break;
            };
            let exited = !matches!(child.try_wait(), Ok(None));
            let next = if exited || started.elapsed() > START_TIMEOUT {
                Launch::Failed
            } else if daemon_is_running() {
                if let Some(window) = panel.window.upgrade() {
                    window.add_toast(libadwaita::Toast::new("Koeを開始しました"));
                }
                Launch::NotStarted
            } else {
                return gtk4::glib::ControlFlow::Continue;
            };
            panel.launch.replace(next);
            panel.render();
            gtk4::glib::ControlFlow::Break
        });
    }

    fn render(&self) {
        if self.rendering.replace(true) {
            return;
        }
        let local = self.engine.selected() == 0;
        self.model_group.set_visible(local);

        let path = self.path.text().to_string();
        let selected = self.selected();
        let usable = models::exists(&path);
        let free_disk = free_disk();
        let job = self.job.borrow().as_ref().map(|job| job.model);
        let states = MODELS.each_ref().map(|model| model.file.state());
        let fits = MODELS
            .each_ref()
            .map(|model| free_disk.is_none_or(|free| free >= model.file.bytes_needed()));
        let recommended = match self.gpu.get() {
            Gpu::Checking => None,
            Gpu::Found(gpu) => recommend(Some(gpu), fits),
            Gpu::NotFound => recommend(None, fits),
        };
        // One button leads the way until a model works: the interrupted
        // download if there is one, otherwise the recommendation.
        let primary = if usable {
            None
        } else {
            (0..MODELS.len())
                .find(|&i| matches!(states[i], FileState::Partial(_)) && fits[i])
                .or(recommended)
        };

        self.gpu_label.set_text(&match self.gpu.get() {
            Gpu::Checking => "GPU: 確認中".to_string(),
            Gpu::NotFound => "GPU: 見つかりません".to_string(),
            Gpu::Found(gpu) if gpu.integrated => "GPU: CPU内蔵".to_string(),
            Gpu::Found(gpu) => format!("GPU: あり（空き {}）", memory_label(gpu.free_bytes)),
        });
        self.disk_label
            .set_text(&free_disk.map_or(String::new(), |free| {
                format!("ディスク空き: {}", amount(free))
            }));

        for (index, row) in self.rows.iter().enumerate() {
            row.render(RowView {
                state: states[index],
                selected: selected == Some(index),
                pending: self.is_pending(),
                downloading: job == Some(index),
                other_downloading: job.is_some_and(|model| model != index),
                recommended: !usable && recommended == Some(index),
                primary: primary == Some(index),
                missing_disk: free_disk
                    .filter(|_| !fits[index] && !states[index].is_usable())
                    .map(|free| (MODELS[index].file.bytes_needed(), free)),
                size: MODELS[index].file.size,
            });
        }
        self.custom.set_subtitle(&match selected {
            Some(_) => "上級者向け".to_string(),
            None if usable => format!("使用中: {path}"),
            None if path.trim().is_empty() => "未指定".to_string(),
            None => format!("ファイルが見つかりません: {path}"),
        });

        let status = self.status(local, usable, selected, job, recommended, fits, free_disk);
        self.status_group.set_visible(status.is_some());
        if let Some(status) = status {
            self.status.set_title(&status.title);
            self.status.set_subtitle(&status.subtitle);
            self.status_icon.set_icon_name(Some(status.icon));
            self.status_icon.set_css_classes(&[status.class]);
            self.start.set_visible(status.start);
        }
        self.rendering.set(false);
        self.render_progress();
    }

    fn render_progress(&self) {
        let job = self.job.borrow();
        for (index, row) in self.rows.iter().enumerate() {
            let size = MODELS[index].file.size;
            let (received, remaining) = match job.as_ref().filter(|job| job.model == index) {
                Some(job) => match job.progress {
                    Progress::Verifying => (size, "ファイルを確認しています".to_string()),
                    Progress::Receiving(received) => (
                        received,
                        job.started
                            .and_then(|(at, from)| {
                                // The count restarts when the server cannot resume.
                                let gained = received.saturating_sub(from);
                                remaining_label(at.elapsed(), gained, size - received)
                            })
                            .unwrap_or_default(),
                    ),
                },
                None => match MODELS[index].file.state() {
                    FileState::Partial(received) => (received, String::new()),
                    _ => continue,
                },
            };
            row.bar.set_fraction(received as f64 / size as f64);
            row.amount.set_text(&format!(
                "{} / {}（{}%）",
                amount(received),
                amount(size),
                received * 100 / size
            ));
            row.remaining.set_text(&remaining);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn status(
        &self,
        local: bool,
        usable: bool,
        selected: Option<usize>,
        job: Option<usize>,
        recommended: Option<usize>,
        fits: [bool; 2],
        free_disk: Option<u64>,
    ) -> Option<Status> {
        if job.is_some() {
            return Some(Status::info(
                "ダウンロードしています",
                "ウィンドウを閉じると中断し、次回は続きから再開します",
            ));
        }
        if let Some((model, error)) = self.error.borrow().as_ref().filter(|_| local) {
            let subtitle = match (error, MODELS[*model].file.state()) {
                (DownloadError::Io(detail), _) => detail.clone(),
                (DownloadError::DiskFull, _) => {
                    "空き容量を増やすと、続きから再開できます".to_string()
                }
                (_, FileState::Partial(received)) => {
                    format!("{}まで保存済みです。続きから再開できます", amount(received))
                }
                _ => "もう一度ダウンロードしてください".to_string(),
            };
            let mut status = Status::warning(error.to_string(), subtitle);
            // Another model may work even though this download failed.
            status.start = usable && !daemon_is_running();
            return Some(status);
        }
        match &*self.launch.borrow() {
            Launch::Starting => {
                return Some(Status::info(
                    "Koeを起動しています",
                    "モデルの読み込みに時間がかかることがあります",
                ))
            }
            Launch::Failed => {
                let mut status = Status::warning(
                    "Koeを起動できませんでした".to_string(),
                    "ターミナルで koe を実行すると、理由が表示されます".to_string(),
                );
                status.start = true;
                return Some(status);
            }
            Launch::NotStarted => {}
        }
        if !local || usable {
            if !daemon_is_running() {
                let title = if local {
                    "モデルの準備ができました"
                } else {
                    "OpenAI APIで文字にします"
                };
                let subtitle = if (self.ai_ready.borrow())() {
                    ""
                } else {
                    "文章を整えるAIは未設定です。「AI」のページで設定するまでは、文字起こしをそのまま入力します"
                };
                return Some(Status {
                    icon: "object-select-symbolic",
                    class: "success",
                    title: title.to_string(),
                    subtitle: subtitle.to_string(),
                    start: true,
                });
            }
            if local && self.is_pending() {
                let title = selected.map_or("指定したモデル", |model| MODELS[model].title);
                return Some(Status::info(
                    &format!("ウィンドウを閉じると{title}に切り替わります"),
                    "",
                ));
            }
            return None;
        }
        if selected.is_none() && !self.path.text().trim().is_empty() {
            return Some(Status::warning(
                "指定したモデルファイルが見つかりません".to_string(),
                "場所を直すか、下のモデルをダウンロードしてください".to_string(),
            ));
        }
        if MODELS.iter().any(|model| model.file.state().is_usable()) {
            return Some(Status::info("使うモデルを選んでください", ""));
        }
        if let (Some(free), false) = (free_disk, fits[HIGH_ACCURACY]) {
            return Some(if fits[LIGHTWEIGHT] {
                Status::warning(
                    format!("空き容量が{}のため、高精度は入りません", amount(free)),
                    "軽量なら入ります".to_string(),
                )
            } else {
                Status::warning(
                    format!("空き容量が{}のため、モデルが入りません", amount(free)),
                    format!(
                        "軽量には{}の空きが必要です",
                        amount(MODELS[LIGHTWEIGHT].file.bytes_needed())
                    ),
                )
            });
        }
        let subtitle = match (self.gpu.get(), recommended) {
            (Gpu::NotFound, _) => "GPUが見つからなかったため、軽量をおすすめしています".to_string(),
            (Gpu::Found(gpu), Some(LIGHTWEIGHT)) if gpu.integrated => {
                "GPUがCPU内蔵のため、軽量をおすすめしています".to_string()
            }
            (Gpu::Found(_), Some(LIGHTWEIGHT)) => {
                "GPUの空きメモリが足りないため、軽量をおすすめしています".to_string()
            }
            _ => String::new(),
        };
        Some(Status::info(
            "音声認識モデルを1回ダウンロードするとKoeを使えます",
            &subtitle,
        ))
    }
}

struct Status {
    icon: &'static str,
    class: &'static str,
    title: String,
    subtitle: String,
    start: bool,
}

impl Status {
    fn info(title: &str, subtitle: &str) -> Self {
        Self {
            icon: "dialog-information-symbolic",
            class: "dim-label",
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            start: false,
        }
    }

    fn warning(title: String, subtitle: String) -> Self {
        Self {
            icon: "dialog-warning-symbolic",
            class: "warning",
            title,
            subtitle,
            start: false,
        }
    }
}

struct RowView {
    state: FileState,
    selected: bool,
    /// Koe still runs with the previous choice until the window closes.
    pending: bool,
    downloading: bool,
    other_downloading: bool,
    recommended: bool,
    primary: bool,
    /// (needed, free) when the download would not fit.
    missing_disk: Option<(u64, u64)>,
    size: u64,
}

impl Row {
    fn new(model: &Model) -> Self {
        let radio = gtk4::CheckButton::builder()
            .valign(gtk4::Align::Center)
            .tooltip_text(format!("{}を使う", model.title))
            .build();

        let title = gtk4::Label::new(Some(model.title));
        let size = gtk4::Label::builder()
            .label(size_label(model.file.size))
            .css_classes(["dim-label"])
            .build();
        let badge = badge();
        let recommended = badge_with("おすすめ", "accent");
        let heading = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        for label in [&title, &size, &badge, &recommended] {
            heading.append(label);
        }
        let note = caption(model.note);
        note.set_xalign(0.0);
        note.set_wrap(true);
        let problem = gtk4::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "warning"])
            .build();

        let bar = gtk4::ProgressBar::new();
        let amount = gtk4::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .css_classes(["caption", "numeric"])
            .build();
        let remaining = caption("");
        let numbers = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        numbers.append(&amount);
        numbers.append(&remaining);
        let progress = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        progress.set_margin_top(4);
        progress.append(&bar);
        progress.append(&numbers);

        let text = gtk4::Box::new(gtk4::Orientation::Vertical, 3);
        text.set_hexpand(true);
        text.set_valign(gtk4::Align::Center);
        text.append(&heading);
        text.append(&note);
        text.append(&problem);
        text.append(&progress);

        let discard = gtk4::Button::builder()
            .label("破棄")
            .tooltip_text("途中まで受け取ったデータを削除します")
            .valign(gtk4::Align::Center)
            .css_classes(["flat"])
            .build();
        let action = gtk4::Button::builder().valign(gtk4::Align::Center).build();

        let content = gtk4::Box::new(gtk4::Orientation::Horizontal, 12);
        content.set_margin_start(12);
        content.set_margin_end(12);
        content.set_margin_top(10);
        content.set_margin_bottom(10);
        content.append(&radio);
        content.append(&text);
        content.append(&discard);
        content.append(&action);
        let row = libadwaita::PreferencesRow::builder()
            .title(model.title)
            .activatable(false)
            .child(&content)
            .build();

        Self {
            row,
            radio,
            badge,
            recommended,
            problem,
            progress,
            bar,
            amount,
            remaining,
            discard,
            action,
        }
    }

    fn render(&self, view: RowView) {
        let usable = view.state.is_usable();
        let partial = matches!(view.state, FileState::Partial(_));

        self.radio.set_sensitive(usable);
        self.radio.set_active(usable && view.selected);

        let (text, class) = if view.downloading {
            ("ダウンロード中", "accent")
        } else if partial {
            ("途中", "warning")
        } else if usable && view.selected && view.pending {
            ("選択中", "accent")
        } else if usable && view.selected {
            ("使用中", "success")
        } else if usable {
            ("ダウンロード済み", "dim-label")
        } else {
            ("未ダウンロード", "dim-label")
        };
        self.badge.set_text(text);
        self.badge.set_css_classes(&["koe-badge", "caption", class]);
        self.recommended
            .set_visible(view.recommended && !view.downloading);

        let problem = if let Some((needed, free)) = view.missing_disk {
            format!("空き容量が{}足りません", amount(needed - free))
        } else if view.state == FileState::SizeDiffers && !view.downloading {
            "ファイルの大きさが配布版と違います。使えないときはダウンロードし直してください"
                .to_string()
        } else {
            String::new()
        };
        self.problem.set_text(&problem);
        self.problem.set_visible(!problem.is_empty());

        self.progress.set_visible(view.downloading || partial);
        self.discard.set_visible(partial && !view.downloading);
        self.discard.set_sensitive(!view.other_downloading);

        self.action
            .set_visible(view.downloading || view.state != FileState::Installed);
        self.action.set_label(&if view.downloading {
            "中止".to_string()
        } else if partial {
            "続きから再開".to_string()
        } else if usable {
            "ダウンロードし直す".to_string()
        } else {
            format!("ダウンロード ({})", size_label(view.size))
        });
        self.action
            .set_sensitive(!view.other_downloading && view.missing_disk.is_none());
        if view.primary && !view.downloading {
            self.action.add_css_class("suggested-action");
        } else {
            self.action.remove_css_class("suggested-action");
        }
    }
}

/// The larger model only pays off when it runs on a separate GPU.
fn recommend(gpu: Option<GpuInfo>, fits: [bool; 2]) -> Option<usize> {
    let fast = gpu.is_some_and(|gpu| !gpu.integrated && gpu.fits(MODELS[HIGH_ACCURACY].file.size));
    if fast && fits[HIGH_ACCURACY] {
        Some(HIGH_ACCURACY)
    } else {
        fits[LIGHTWEIGHT].then_some(LIGHTWEIGHT)
    }
}

fn daemon_is_running() -> bool {
    std::os::unix::net::UnixStream::connect(crate::ipc::socket_path()).is_ok()
}

fn free_disk() -> Option<u64> {
    const FREE: &str = "filesystem::free";
    let dir = models::model_dir();
    let existing = dir.ancestors().find(|path| path.exists())?;
    let info = gtk4::gio::File::for_path(existing)
        .query_filesystem_info(FREE, gtk4::gio::Cancellable::NONE)
        .ok()?;
    info.has_attribute(FREE)
        .then(|| info.attribute_uint64(FREE))
}

fn caption(text: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .css_classes(["caption", "dim-label"])
        .build()
}

fn badge() -> gtk4::Label {
    badge_with("", "dim-label")
}

fn badge_with(text: &str, class: &str) -> gtk4::Label {
    gtk4::Label::builder()
        .label(text)
        .valign(gtk4::Align::Center)
        .css_classes(["koe-badge", "caption", class])
        .build()
}

/// "3.1 GB", "574 MB"
fn size_label(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

/// "1.24 GB", "312 MB", "182 GB"
fn amount(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 100.0 {
        format!("{gb:.0} GB")
    } else if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

/// GPU memory is sold in binary gigabytes.
fn memory_label(bytes: usize) -> String {
    format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
}

fn remaining_label(elapsed: Duration, received: u64, left: u64) -> Option<String> {
    if elapsed < Duration::from_secs(3) || received == 0 {
        return None;
    }
    let seconds = left as f64 / (received as f64 / elapsed.as_secs_f64());
    let minutes = (seconds.round() as u64).div_ceil(60);
    Some(match minutes {
        0 | 1 => "残り1分以内".to_string(),
        2..=59 => format!("残り約{minutes}分"),
        _ => format!("残り約{}時間{}分", minutes / 60, minutes % 60),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: usize = 1 << 30;

    fn gpu(free_bytes: usize, integrated: bool) -> Option<GpuInfo> {
        Some(GpuInfo {
            free_bytes,
            integrated,
        })
    }

    #[test]
    fn recommends_the_large_model_only_for_a_separate_gpu_with_room() {
        let both = [true, true];
        assert_eq!(recommend(gpu(12 * GIB, false), both), Some(HIGH_ACCURACY));
        assert_eq!(recommend(gpu(3 * GIB, false), both), Some(LIGHTWEIGHT));
        assert_eq!(recommend(gpu(24 * GIB, true), both), Some(LIGHTWEIGHT));
        assert_eq!(recommend(None, both), Some(LIGHTWEIGHT));
    }

    #[test]
    fn never_recommends_a_model_that_does_not_fit_on_the_disk() {
        assert_eq!(
            recommend(gpu(12 * GIB, false), [false, true]),
            Some(LIGHTWEIGHT)
        );
        assert_eq!(recommend(gpu(12 * GIB, false), [false, false]), None);
    }

    #[test]
    fn labels_match_the_published_sizes() {
        assert_eq!(size_label(MODELS[HIGH_ACCURACY].file.size), "3.1 GB");
        assert_eq!(size_label(MODELS[LIGHTWEIGHT].file.size), "574 MB");
        assert_eq!(amount(1_240_000_000), "1.24 GB");
        assert_eq!(amount(182_000_000_000), "182 GB");
    }

    #[test]
    fn remaining_time_waits_for_a_measurement() {
        let gb = 1_000_000_000;
        assert_eq!(remaining_label(Duration::from_secs(1), gb, gb), None);
        assert_eq!(remaining_label(Duration::from_secs(9), 0, gb), None);
        assert_eq!(
            remaining_label(Duration::from_secs(120), gb, 2 * gb).as_deref(),
            Some("残り約4分")
        );
        assert_eq!(
            remaining_label(Duration::from_secs(10), gb, gb).as_deref(),
            Some("残り1分以内")
        );
        assert_eq!(
            remaining_label(Duration::from_secs(3600), gb, 2 * gb).as_deref(),
            Some("残り約2時間0分")
        );
    }
}
