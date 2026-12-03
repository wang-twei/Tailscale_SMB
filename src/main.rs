#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod benchmark;

use eframe::egui::{self, Color32};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        mpsc::{self, Receiver, Sender, TryRecvError},
        OnceLock,
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const SMB_PORT: u16 = 445;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const SPEED_TEST_SIZES: [u32; 3] = [8, 64, 256];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct Profile {
    name: String,
    ip: String,
    path: String,
}

#[derive(Clone, PartialEq)]
struct Target {
    ip: IpAddr,
    path: String,
}

impl Target {
    fn parse(ip: &str, path: &str) -> Result<Self, &'static str> {
        let ip = ip.trim_matches(|c: char| c.is_whitespace() || c == '\\' || c == '/');
        let ip = ip
            .strip_prefix('[')
            .and_then(|ip| ip.strip_suffix(']'))
            .unwrap_or(ip)
            .parse::<IpAddr>()
            .map_err(|_| "请输入有效的主机 IPv4 或 IPv6 地址。")?;
        let ip = ip.to_canonical();

        let path = path.trim().trim_matches(['\\', '/']).trim();
        let parts: Vec<_> = path
            .split(['\\', '/'])
            .filter(|part| !part.is_empty())
            .collect();
        if parts.is_empty() {
            return Err("请输入共享文件夹路径，例如 share 或 share\\work。");
        }
        if parts.iter().any(|part| {
            part.ends_with(['.', ' '])
                || part.contains(['<', '>', ':', '"', '|', '?', '*'])
                || part.chars().any(char::is_control)
        }) {
            return Err("共享路径含有无效字符，或目录名以空格或点结尾。");
        }
        Ok(Self {
            ip,
            path: parts.join("\\"),
        })
    }

    fn unc_path(&self, path: &str) -> String {
        // Windows 的 UNC 服务器名使用 IPv6 字面地址格式。
        let server = match self.ip {
            IpAddr::V4(ip) => ip.to_string(),
            IpAddr::V6(ip) => format!("{}.ipv6-literal.net", ip.to_string().replace(':', "-")),
        };
        format!("\\\\{server}\\{path}")
    }

    fn unc(&self) -> String {
        self.unc_path(&self.path)
    }

    fn share_root(&self) -> String {
        let share = self
            .path
            .split_once('\\')
            .map_or(self.path.as_str(), |(share, _)| share);
        self.unc_path(share)
    }

    fn profile(&self) -> Profile {
        Profile {
            name: self.unc(),
            ip: self.ip.to_string(),
            path: self.path.clone(),
        }
    }
}

fn config_path() -> Result<PathBuf, String> {
    dirs::config_dir()
        .map(|dir| dir.join("tailscale-smb-opener").join("config.json"))
        .ok_or_else(|| "无法定位 %APPDATA%。".into())
}

fn load_history(path: &Path) -> Result<Vec<Profile>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| format!("配置格式错误：{err}")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("无法读取配置：{err}")),
    }
}

fn save_history(path: &Path, history: &[Profile]) -> Result<(), String> {
    let parent = path.parent().expect("配置路径包含目录");
    fs::create_dir_all(parent).map_err(|err| format!("无法创建配置目录：{err}"))?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary = parent.join(format!("config-{}-{nonce}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .map_err(|err| format!("无法创建临时配置：{err}"))?;
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        // 写完后在同一目录替换，避免中途退出留下半份 JSON。
        serde_json::to_writer_pretty(&mut file, history)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(temporary);
        return Err(format!("无法保存配置：{err}"));
    }
    Ok(())
}

fn windows_dir() -> PathBuf {
    env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn load_chinese_font(ctx: &egui::Context) -> bool {
    // 字体与进程同寿命，借用数据即可省去 egui 对整份字库的复制。
    static FONT: OnceLock<Option<Box<[u8]>>> = OnceLock::new();
    let data = FONT.get_or_init(|| {
        let directory = windows_dir().join("Fonts");
        ["msyh.ttc", "simhei.ttf", "msyh.ttf", "simsun.ttc"]
            .into_iter()
            .find_map(|name| fs::read(directory.join(name)).ok())
            .map(Vec::into_boxed_slice)
    });
    let Some(data) = data.as_deref() else {
        return false;
    };
    let mut fonts = egui::FontDefinitions::default();
    let family = "Windows Chinese".to_owned();
    fonts
        .font_data
        .insert(family.clone(), egui::FontData::from_static(data).into());
    for fallbacks in fonts.families.values_mut() {
        fallbacks.push(family.clone());
    }
    ctx.set_fonts(fonts);
    true
}

// 外部程序统一通过此处启动，避免弹出命令行窗口。
fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null());
    command
}

fn tailscale_exe() -> Option<PathBuf> {
    let standard = ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|dir| PathBuf::from(dir).join("Tailscale"));
    let path = env::var_os("PATH").unwrap_or_default();
    standard
        .chain(env::split_paths(&path))
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("tailscale.exe"))
        .find(|exe| exe.is_file())
}

#[derive(Clone, Copy, PartialEq)]
enum TailscaleState {
    Checking,
    Running,
    Stopped,
    NotFound,
    Failed,
}

impl TailscaleState {
    fn label(self) -> &'static str {
        match self {
            Self::Checking => "正在检测 Tailscale…",
            Self::Running => "Tailscale 已连接",
            Self::Stopped => "Tailscale 未运行",
            Self::NotFound => "未找到 Tailscale 命令",
            Self::Failed => "无法读取 Tailscale 状态",
        }
    }
}

#[derive(Deserialize)]
struct TailscaleStatus {
    #[serde(rename = "BackendState")]
    backend_state: String,
}

fn check_tailscale() -> TailscaleState {
    let Some(exe) = tailscale_exe() else {
        return TailscaleState::NotFound;
    };
    match hidden_command(exe).args(["status", "--json"]).output() {
        Ok(output) if output.status.success() => {
            match serde_json::from_slice::<TailscaleStatus>(&output.stdout) {
                Ok(status) if status.backend_state == "Running" => TailscaleState::Running,
                Ok(_) => TailscaleState::Stopped,
                Err(_) => TailscaleState::Failed,
            }
        }
        Ok(_) => TailscaleState::Stopped,
        Err(err) if err.kind() == io::ErrorKind::NotFound => TailscaleState::NotFound,
        Err(_) => TailscaleState::Failed,
    }
}

struct Credentials {
    username: String,
    password: String,
}

fn probe(target: &Target) -> Result<(), String> {
    TcpStream::connect_timeout(&SocketAddr::new(target.ip, SMB_PORT), PROBE_TIMEOUT)
        .map(drop)
        .map_err(|err| match err.kind() {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                "445 端口连接超时，请检查目标主机防火墙或 SMB 服务。".into()
            }
            io::ErrorKind::ConnectionRefused => {
                "目标主机拒绝了 445 端口连接，请确认 SMB 服务已启动。".into()
            }
            io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
                "目标主机不可达，请检查 IP 地址和网络连接。".into()
            }
            _ => format!("无法连接目标主机的 445 端口：{err}"),
        })
}

fn authenticate(target: &Target, credentials: Credentials) -> Result<(), String> {
    let mut command = hidden_command(windows_dir().join("System32").join("net.exe"));
    let Credentials { username, password } = credentials;

    // net.exe 将星号视为提示符，将 / 开头的参数视为选项。
    // 遇到此类密码时改用它的标准输入，避免误触发选项。
    let via_stdin = password == "*" || password.starts_with('/');
    command
        .arg("use")
        .arg(target.share_root())
        .arg(if via_stdin { "*" } else { &password })
        .arg(format!("/user:{username}"));

    let output = if via_stdin {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("无法启动 SMB 认证：{err}"))?;
        let sent = writeln!(child.stdin.take().expect("已配置管道"), "{password}\r");
        let output = child.wait_with_output();
        sent.map_err(|err| format!("无法向 net use 提交密码：{err}"))?;
        output
    } else {
        command.output()
    }
    .map_err(|err| format!("无法执行 SMB 认证：{err}"))?;

    if output.status.success() {
        return Ok(());
    }

    // 只提取已知错误号，避免把命令输出或凭据暴露给界面。
    let code = output
        .stderr
        .split(|b| !b.is_ascii_digit())
        .find(|number| matches!(*number, b"5" | b"53" | b"67" | b"86" | b"1219" | b"1326"));
    Err(match code {
        Some(b"5") => "SMB 访问被拒绝（5），请检查账户或共享权限。".into(),
        Some(b"53") => "找不到网络路径（53），请检查目标地址和 SMB 服务。".into(),
        Some(b"67") => "找不到共享（67），请检查共享名称。".into(),
        Some(b"86" | b"1326") => "SMB 登录失败，请检查用户名、域和密码。".into(),
        Some(b"1219") => "Windows 已用其他凭据连接此主机（1219）。请断开原连接后重试。".into(),
        _ => format!(
            "SMB 认证失败（net use {}），请检查凭据和共享权限。",
            output.status
        ),
    })
}

fn open_in_explorer(target: &Target) -> Result<(), String> {
    // 路径已排除引号和末尾分隔符，显式引用以兼容 Explorer 对逗号的解析。
    hidden_command(windows_dir().join("explorer.exe"))
        .raw_arg(format!("\"{}\"", target.unc()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|err| format!("无法启动资源管理器：{err}"))
}

enum Event {
    Tailscale(TailscaleState),
    Progress(&'static str),
    History(Result<Vec<Profile>, String>),
    Speed(benchmark::Update),
    Finished(Result<&'static str, String>),
}

enum SharedAction {
    Open,
    TestSpeed(u32),
}

struct SpeedResult {
    target: Target,
    size_mib: u32,
    upload: Option<Duration>,
    download: Option<Duration>,
}

impl SpeedResult {
    fn rate(&self, elapsed: Option<Duration>) -> String {
        match elapsed {
            Some(elapsed) if !elapsed.is_zero() => {
                format!(
                    "{:.2} MiB/s",
                    f64::from(self.size_mib) / elapsed.as_secs_f64()
                )
            }
            _ => "—".into(),
        }
    }
}

struct Worker {
    tx: Sender<Event>,
    ctx: egui::Context,
}

impl Worker {
    fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            self.ctx.request_repaint();
        }
    }

    fn update_tailscale(&self) -> TailscaleState {
        let state = check_tailscale();
        self.send(Event::Tailscale(state));
        state
    }

    fn update_history(&self, history: Vec<Profile>) {
        let result = config_path()
            .and_then(|path| save_history(&path, &history))
            .map(|()| history);
        self.send(Event::History(result));
    }
}

struct App {
    tailscale: TailscaleState,
    history: Vec<Profile>,
    ip: String,
    path: String,
    username: String,
    password: String,
    remember: bool,
    force: bool,
    speed_test_size: u32,
    speed_result: Option<SpeedResult>,
    status: String,
    status_error: bool,
    config_error: Option<String>,
    events: Option<Receiver<Event>>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let has_chinese_font = load_chinese_font(&cc.egui_ctx);
        let mut app = Self {
            tailscale: TailscaleState::Checking,
            history: Vec::new(),
            ip: String::new(),
            path: String::new(),
            username: String::new(),
            password: String::new(),
            remember: false,
            force: false,
            speed_test_size: 64,
            speed_result: None,
            status: String::new(),
            status_error: false,
            config_error: None,
            events: None,
        };
        app.start_job(&cc.egui_ctx, "正在加载配置…", move |worker| {
            worker.send(Event::History(
                config_path().and_then(|path| load_history(&path)),
            ));
            worker.send(Event::Progress("正在检测 Tailscale…"));
            worker.update_tailscale();
            Ok(if has_chinese_font {
                "就绪"
            } else {
                "Chinese system font unavailable. Install a Windows Chinese language font."
            })
        });
        app
    }

    fn set_status(&mut self, result: Result<&str, String>) {
        self.status_error = result.is_err();
        self.status = match result {
            Ok(message) => message.to_owned(),
            Err(message) => message,
        };
    }

    fn start_job<F>(&mut self, ctx: &egui::Context, message: &'static str, job: F)
    where
        F: FnOnce(&Worker) -> Result<&'static str, String> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        self.events = Some(rx);
        self.set_status(Ok(message));
        let worker = Worker {
            tx,
            ctx: ctx.clone(),
        };
        thread::spawn(move || worker.send(Event::Finished(job(&worker))));
    }

    fn receive_events(&mut self) {
        while let Some(rx) = &self.events {
            match rx.try_recv() {
                Ok(Event::Tailscale(state)) => self.tailscale = state,
                Ok(Event::Progress(message)) => self.set_status(Ok(message)),
                Ok(Event::History(Ok(history))) => {
                    if self.ip.is_empty() && self.path.is_empty() {
                        if let Some(last) = history.first() {
                            self.ip.clone_from(&last.ip);
                            self.path.clone_from(&last.path);
                        }
                    }
                    self.history = history;
                    self.config_error = None;
                }
                Ok(Event::History(Err(err))) => self.config_error = Some(err),
                Ok(Event::Speed(update)) => self.update_speed_result(update),
                Ok(Event::Finished(result)) => {
                    self.events = None;
                    self.set_status(result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.events = None;
                    if self.tailscale == TailscaleState::Checking {
                        self.tailscale = TailscaleState::Failed;
                    }
                    self.set_status(Err("后台任务异常结束，请重试。".into()));
                }
            }
        }
    }

    fn update_speed_result(&mut self, update: benchmark::Update) {
        match update {
            benchmark::Update::Uploading => self.set_status(Ok("正在上传测速文件…")),
            benchmark::Update::Downloading => self.set_status(Ok("正在下载测速文件…")),
            benchmark::Update::Uploaded(elapsed) => {
                if let Some(result) = &mut self.speed_result {
                    result.upload = Some(elapsed);
                }
            }
            benchmark::Update::Downloaded(elapsed) => {
                if let Some(result) = &mut self.speed_result {
                    result.download = Some(elapsed);
                }
            }
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.tailscale = TailscaleState::Checking;
        self.start_job(ctx, "正在检测 Tailscale…", |worker| {
            Ok(worker.update_tailscale().label())
        });
    }

    fn delete_history(&mut self, ctx: &egui::Context, index: usize) {
        let mut history = self.history.clone();
        history.remove(index);
        self.start_job(ctx, "正在删除历史记录…", move |worker| {
            save_history(&config_path()?, &history)?;
            worker.send(Event::History(Ok(history)));
            Ok("已删除历史记录。")
        });
    }

    fn connect(&mut self, ctx: &egui::Context, action: SharedAction) {
        let target = match Target::parse(&self.ip, &self.path) {
            Ok(target) => target,
            Err(err) => return self.set_status(Err(err.into())),
        };
        let username = self.username.trim();
        if username.is_empty() && !self.password.is_empty() {
            return self.set_status(Err("已填写密码，请同时填写用户名。".into()));
        }
        if username.chars().any(char::is_control) || self.password.contains(['\0', '\r', '\n']) {
            return self.set_status(Err("用户名或密码包含无法提交的控制字符。".into()));
        }
        let credentials = (!username.is_empty()).then(|| Credentials {
            username: username.to_owned(),
            password: self.password.clone(),
        });
        let history = self.remember.then(|| {
            let profile = target.profile();
            let mut history = self.history.clone();
            history.retain(|saved| saved.ip != profile.ip || saved.path != profile.path);
            history.insert(0, profile);
            history
        });
        if let SharedAction::TestSpeed(size_mib) = action {
            self.speed_result = Some(SpeedResult {
                target: target.clone(),
                size_mib,
                upload: None,
                download: None,
            });
        }
        let force = self.force;
        self.tailscale = TailscaleState::Checking;
        self.start_job(ctx, "正在检测 Tailscale…", move |worker| {
            let state = worker.update_tailscale();
            if let Some(history) = history {
                worker.send(Event::Progress("正在保存配置…"));
                worker.update_history(history);
            }
            if state != TailscaleState::Running && !force {
                return Err(format!("{}。可勾选“未连接时仍尝试”后重试。", state.label()));
            }
            worker.send(Event::Progress("正在探测 445 端口…"));
            probe(&target)?;
            if let Some(credentials) = credentials {
                worker.send(Event::Progress("正在进行 SMB 认证…"));
                authenticate(&target, credentials)?;
            }
            match action {
                SharedAction::Open => {
                    worker.send(Event::Progress("正在打开资源管理器…"));
                    open_in_explorer(&target)?;
                    Ok("连接成功，已请求资源管理器打开共享文件夹。")
                }
                SharedAction::TestSpeed(size_mib) => {
                    worker.send(Event::Progress("正在创建测速文件…"));
                    benchmark::measure(Path::new(&target.unc()), size_mib, |update| {
                        worker.send(Event::Speed(update));
                    })?;
                    Ok("测速完成。")
                }
            }
        });
    }

    fn speed_controls(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            let start = ui
                .button("测试上传 / 下载")
                .on_hover_text("在目标目录创建临时文件，需要读写和删除权限。");
            ui.label("测试文件");
            egui::ComboBox::from_id_salt("speed_test_size")
                .width(85.0)
                .selected_text(format!("{} MiB", self.speed_test_size))
                .show_ui(ui, |ui| {
                    for size in SPEED_TEST_SIZES {
                        ui.selectable_value(&mut self.speed_test_size, size, format!("{size} MiB"));
                    }
                });
            if start.clicked() {
                self.connect(ctx, SharedAction::TestSpeed(self.speed_test_size));
            }
        });

        if let Some(result) = &self.speed_result {
            if (result.upload.is_some() || result.download.is_some())
                && result.size_mib == self.speed_test_size
                && Target::parse(&self.ip, &self.path).as_ref() == Ok(&result.target)
            {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(format!("上传  {}", result.rate(result.upload)));
                    ui.separator();
                    ui.strong(format!("下载  {}", result.rate(result.download)));
                });
            }
        }
    }

    fn history_picker(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let current = Target::parse(&self.ip, &self.path).ok();
        let mut selected = current.and_then(|target| {
            let ip = target.ip.to_string();
            self.history
                .iter()
                .position(|profile| profile.ip == ip && profile.path == target.path)
        });
        let previous = selected;
        ui.horizontal(|ui| {
            let title = selected.map_or("选择历史记录", |index| {
                self.history[index].name.as_str()
            });
            let delete = egui::Button::new("删除");
            let width = (ui.available_width() - ui.spacing().item_spacing.x - 52.0).max(100.0);
            egui::ComboBox::from_id_salt("history")
                .width(width)
                .truncate()
                .selected_text(title)
                .show_ui(ui, |ui| {
                    for (index, profile) in self.history.iter().enumerate() {
                        ui.selectable_value(&mut selected, Some(index), &profile.name);
                    }
                });
            if ui.add_enabled(selected.is_some(), delete).clicked() {
                if let Some(index) = selected {
                    self.delete_history(ctx, index);
                }
            }
        });
        if selected != previous {
            if let Some(profile) = selected.and_then(|index| self.history.get(index)) {
                self.ip.clone_from(&profile.ip);
                self.path.clone_from(&profile.path);
                self.username.clear();
                self.password.clear();
                self.set_status(Ok("已加载历史记录。"));
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.receive_events();
        let busy = self.events.is_some();
        let visuals = ctx.style().visuals.clone();
        let (green, red) = if visuals.dark_mode {
            (
                Color32::from_rgb(105, 199, 144),
                Color32::from_rgb(255, 144, 144),
            )
        } else {
            (
                Color32::from_rgb(26, 119, 70),
                Color32::from_rgb(171, 46, 51),
            )
        };

        egui::TopBottomPanel::top("tailscale").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                let dot = match self.tailscale {
                    TailscaleState::Checking => visuals.weak_text_color(),
                    TailscaleState::Running => green,
                    _ => red,
                };
                ui.painter().circle_filled(rect.center(), 4.0, dot);
                ui.strong(self.tailscale.label());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!busy, egui::Button::new("刷新状态"))
                        .clicked()
                    {
                        self.refresh(ctx);
                    }
                });
            });
            ui.add_space(4.0);
        });

        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if busy {
                    ui.spinner();
                }
                let color = if self.status_error {
                    red
                } else {
                    visuals.text_color()
                };
                ui.colored_label(color, &self.status);
            });
            if let Some(err) = &self.config_error {
                ui.colored_label(red, err);
            }
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    ui.add_space(4.0);
                    ui.strong("历史记录");
                    ui.add_enabled_ui(!self.history.is_empty(), |ui| self.history_picker(ui, ctx));
                    ui.add_space(9.0);
                    ui.label("主机 IP");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ip)
                            .hint_text("100.x.y.z")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                    ui.label("共享文件夹路径");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.path)
                            .hint_text(r"share\work")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(7.0);
                    egui::CollapsingHeader::new("可选认证").show(ui, |ui| {
                        ui.label("用户名");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.username)
                                .hint_text(r"域\用户名")
                                .desired_width(f32::INFINITY),
                        );
                        ui.label("密码");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.password)
                                .password(true)
                                .desired_width(f32::INFINITY),
                        );
                    });
                    ui.add_space(7.0);
                    ui.checkbox(&mut self.remember, "记住当前配置");
                    ui.checkbox(&mut self.force, "未连接时仍尝试");
                    ui.add_space(8.0);
                    let open = egui::Button::new(egui::RichText::new("打开共享文件夹").strong())
                        .selected(true)
                        .min_size(egui::vec2(ui.available_width(), 32.0));
                    if ui.add(open).clicked() {
                        self.connect(ctx, SharedAction::Open);
                    }
                    self.speed_controls(ui, ctx);
                });
            });
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([480.0, 470.0])
            .with_min_inner_size([390.0, 360.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Tailscale SMB",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_unc_and_authenticates_only_at_share_root() {
        let target = Target::parse(r"  \\100.64.0.1\\ ", r" \\资料//工作 文档\\ ").unwrap();
        assert_eq!(target.unc(), r"\\100.64.0.1\资料\工作 文档");
        assert_eq!(target.share_root(), r"\\100.64.0.1\资料");
        assert_eq!(
            Target::parse(r"\[fd7a:115c:a1e0::1]\", "share")
                .unwrap()
                .unc(),
            r"\\fd7a-115c-a1e0--1.ipv6-literal.net\share"
        );
        assert!(Target::parse("100.64.0.1", r"share\..\other").is_err());
    }

    #[test]
    fn history_json_contains_only_the_three_profile_fields() {
        let profile = Target::parse("100.64.0.1", "share").unwrap().profile();
        let json = serde_json::to_value([&profile]).unwrap();
        let fields = json[0].as_object().unwrap();
        assert_eq!(fields.len(), 3);
        for field in ["name", "ip", "path"] {
            assert!(fields.contains_key(field));
        }
        assert_eq!(
            serde_json::from_value::<Vec<Profile>>(json).unwrap(),
            [profile]
        );
    }

    #[test]
    fn history_can_be_reloaded_and_replaced_after_deletion() {
        let folder =
            env::temp_dir().join(format!("tailscale-smb-history-test-{}", std::process::id()));
        let path = folder.join("config.json");
        let first = Target::parse("100.64.0.1", "one").unwrap().profile();
        let last = Target::parse("100.64.0.2", "two").unwrap().profile();
        assert!(load_history(&path).unwrap().is_empty());
        save_history(&path, &[last.clone(), first]).unwrap();
        let mut history = load_history(&path).unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0], last);
        history.remove(1);
        save_history(&path, &history).unwrap();
        assert_eq!(load_history(&path).unwrap(), [last]);
        fs::remove_file(path).unwrap();
        fs::remove_dir(folder).unwrap();
    }
}
