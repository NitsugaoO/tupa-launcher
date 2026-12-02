//! Provider：一个关键字对应一类功能。
//!
//! **加功能 = 加一个 provider 文件**，不需要打包、不需要重启框架
//! （需求 N2）。实现 [`Provider`] trait 后在 [`build`] 里注册即可。
//!
//! 输入以 `:` 开头时进入命令模式（`:app code`）；不带 `:` 的整行是默认
//! provider 的搜索词。命令列表本身也是一个 provider（见 [`commands`]）。

pub mod all;
pub mod apps;
pub mod blog;
pub mod commands;
pub mod config_items;
pub mod everything;
pub mod favorites;
pub mod go;
pub mod hist;
pub mod home;
pub mod switch;
pub mod web;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;
use serde::{Deserialize, Serialize};

use crate::config::Config;

/// 结果条目的大类，决定徽标显示
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Kind {
    App,
    File,
    Dir,
    Setting,
    Command,
    /// 网页（浏览器历史 / 用户直接给的 URL）
    Web,
    /// 命令列表里的命令（回车只是把输入补成 `:<命令> `）
    Help,
    /// 开关 / 选项 / 数值（`:set`）
    Switch,
    /// 最近执行过的命令（开屏列表用）
    History,
    /// 剪贴板里的路径 / 网址（开屏第一行，顺手可用）
    Clip,
}

impl Kind {
    pub fn badge(self) -> &'static str {
        match self {
            Kind::App => "app",
            Kind::File => "file",
            Kind::Dir => "dir",
            Kind::Setting => "cfg",
            Kind::Command => "run",
            Kind::Web => "web",
            Kind::Help => "cmd",
            Kind::Switch => "set",
            Kind::History => "rec",
            Kind::Clip => "clip",
        }
    }

    /// 这类条目默认的列宽规格（`None` = 用列表级默认）。
    ///
    /// 版式挂在**内容类型**上而不是列表上：开屏 / `all` / `hist` 这些混装列表里
    /// 每行按自己的类型排版（web 行给 URL 更多宽度，`cfg` 行四列各得其所）。
    /// 数值都引用对应 provider 的常量，不另写一份。
    pub fn columns(self) -> Option<&'static [Column]> {
        match self {
            Kind::Web => Some(web::COLUMNS),
            Kind::Setting => Some(config_items::COLUMNS),
            Kind::Switch => Some(switch::COLUMNS),
            Kind::Help | Kind::Command => Some(commands::COLUMNS),
            Kind::History => Some(home::COLUMNS),
            // app / file / dir / clip：列表级默认（一般就是两列）
            Kind::App | Kind::File | Kind::Dir | Kind::Clip => None,
        }
    }

    /// 从徽标反查（`fav:app` 的参数解析用）
    pub fn from_badge(badge: &str) -> Option<Kind> {
        [
            Kind::App,
            Kind::File,
            Kind::Dir,
            Kind::Setting,
            Kind::Command,
            Kind::Web,
            Kind::Help,
            Kind::Switch,
            Kind::Clip,
        ]
        .into_iter()
        .find(|kind| kind.badge() == badge)
    }
}

/// 一列的宽度规格。
///
/// 所有列先拿到 `min`，剩下的宽度按 `weight` 的比例分配，分配时不超过 `max`
/// （`max = 0` 表示不限）。具体实现在 `ui::layout_columns`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    /// 占多少「份」
    pub weight: u16,
    /// 最少给多少列（终端太窄时会被压缩）
    pub min: u16,
    /// 最多给多少列；`0` = 不限
    pub max: u16,
}

impl Column {
    pub const fn new(weight: u16, min: u16, max: u16) -> Self {
        Column { weight, min, max }
    }
}

/// 默认两列：标题（5 份、最少 12 列）+ 副标题（3 份）
pub const DEFAULT_COLUMNS: &[Column] = &[Column::new(5, 12, 0), Column::new(3, 0, 0)];

/// 一组结果的行宽怎么算。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowLayout {
    /// 整表一套列宽，同类内容对齐成表（默认，`app` / `web` / `set` 这些都是）
    Aligned,
    /// 每行按内容自然宽度、段间只留固定间隔（开屏那种混装列表）
    Natural,
}

/// 条目的交互类型。
///
/// 默认（[`Control::Run`]）就是「回车执行、然后隐藏面板」的老行为；
/// 开关 / 选项 / 数值类条目在执行后**不隐藏**，只刷新当前列表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Control {
    /// 普通动作：回车执行并隐藏面板
    #[default]
    Run,
    /// 空格 / 回车切换开 / 关
    Toggle { value: bool },
    /// ←→ 在选项里切换
    Choice { options: Vec<String>, index: usize },
    /// ←→ 按 `step` 调整，回车提交
    Number {
        value: i64,
        min: i64,
        max: i64,
        step: i64,
        suffix: String,
    },
    /// 只读信息 + 一个动作：状态列显示 `detail`，回车执行（例如「更新订阅」）
    Action { detail: String },
    /// 状态还在后台读取中（渐进式加载的占位）
    Loading,
    /// 读不到当前状态（脚本失败 / 设备不支持）
    Unavailable,
}

impl Control {
    /// 是不是需要面板内交互的条目（不是普通动作）
    pub fn is_control(&self) -> bool {
        !matches!(self, Control::Run)
    }

    /// 状态列显示的文本（普通条目为空）
    pub fn label(&self) -> String {
        match self {
            Control::Run => String::new(),
            Control::Toggle { value } => {
                if *value {
                    crate::i18n::control_on().to_string()
                } else {
                    crate::i18n::control_off().to_string()
                }
            }
            Control::Choice { options, index } => options.get(*index).cloned().unwrap_or_default(),
            Control::Number { value, suffix, .. } => format!("{value}{suffix}"),
            Control::Action { detail } => detail.clone(),
            Control::Loading => crate::i18n::control_loading().to_string(),
            Control::Unavailable => crate::i18n::control_unavailable().to_string(),
        }
    }

    /// ←→ 调整本地值。返回是否真的变了（`Unavailable` / `Run` 不处理）。
    pub fn adjust(&mut self, delta: isize) -> bool {
        match self {
            Control::Toggle { value } => {
                if delta == 0 {
                    return false;
                }
                *value = !*value;
                true
            }
            Control::Choice { options, index } => {
                if options.is_empty() {
                    return false;
                }
                let len = options.len() as isize;
                *index = (*index as isize + delta).rem_euclid(len) as usize;
                true
            }
            Control::Number {
                value,
                min,
                max,
                step,
                ..
            } => {
                *value = (*value + delta as i64 * (*step).max(1)).clamp(*min, *max);
                true
            }
            Control::Run | Control::Action { .. } | Control::Loading | Control::Unavailable => false,
        }
    }
}

/// 选中一条结果后要执行的动作
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// 用系统默认程序打开（文件 / 文件夹）
    Open(PathBuf),
    /// 用默认浏览器打开一个网址
    OpenUrl(String),
    /// 启动一个程序
    Launch {
        command: String,
        args: Vec<String>,
        /// `true` 时通过 ShellExecute 的 `runas` 提权（会弹 UAC）
        elevated: bool,
    },
    /// 执行一条命令
    RunCommand {
        command: String,
        elevated: bool,
        /// `true` = 后台执行（输出丢弃）；`false` = 开一个可见终端窗口
        background: bool,
    },
    /// 在新终端窗口里运行一个 TUI 程序（yazi / pi）
    LaunchInTerminal {
        command: String,
        /// 启动前先切到这个目录
        dir: Option<PathBuf>,
    },
    /// 在文件资源管理器里定位
    Reveal(PathBuf),
    /// 在编辑器里打开某个文件的指定行
    OpenInEditor { file: PathBuf, line: usize },
    /// 新建一篇博客文章（已存在则不覆盖），然后在编辑器里打开
    CreateBlogPost { path: PathBuf, title: String },
    /// 后台跑 `pnpm admin`，就绪后打开管理页（已在跑则只打开）
    BlogAdmin { dir: PathBuf, url: String },
    /// 后台跑 `pnpm server`（Hexo 本地预览），就绪后打开预览页
    BlogPreview { dir: PathBuf, url: String },
    /// 停掉占着这个端口的本地服务（无窗口的后台进程，只能从这里关）
    ServeStop { port: u16, name: String },
    /// 一次停掉所有在跑的本地服务（`:blog:stop`）
    ServeStopAll { targets: Vec<ServeTarget> },
    /// 把面板输入替换成这段文本（命令列表用，不执行任何东西）
    FillInput(String),
    /// 把 `actions.toml` 里的某个开关 / 选项 / 数值设成新值
    SetControl { id: String, value: String },
}

/// [`Action::ServeStopAll`] 的一项
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeTarget {
    pub port: u16,
    /// 用户可见的称呼（`本地预览`），用在结果 / 错误文案里
    pub name: String,
}

impl Action {
    /// `Ctrl+E`（定位到资源管理器）要打开的目标路径。
    ///
    /// 哪些动作有可定位路径是 [`Action`] 自己的知识，收拢在这里：
    /// 新增变体时在这一处处理（`Err` 里给用户可见文案），
    /// 调用方（`app::reveal_selected`）不再逐个枚举。
    pub(crate) fn reveal_target(&self) -> Result<PathBuf, String> {
        match self {
            Action::Open(path) | Action::Reveal(path) => Ok(path.clone()),
            // app 条目：解析出真实的 exe 位置（`.lnk` 会跟到目标）
            Action::Launch { command, .. } => crate::util::resolve_executable(command)
                .ok_or_else(|| crate::i18n::not_found(command)),
            // 其余动作没有可以定位的路径（网址 / 命令 / 控件 / 清理…）。
            // 以前按下去是静默无反应，看起来像坏了；现在调用方会显出红提示
            _ => Err(crate::i18n::cannot_reveal().to_string()),
        }
    }
}

/// 一条结果：徽标（由 [`Kind`] 决定）+ 若干列文本 + 动作
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub kind: Kind,
    pub columns: Vec<String>,
    pub action: Action,
    /// 交互类型。旧收藏文件里没有这个字段，读出来就是 [`Control::Run`]。
    #[serde(default)]
    pub control: Control,
}

impl Item {
    /// 把历史 / 收藏里的 `Action::Launch` 重新绑定到**当前配置**。
    ///
    /// 为什么需要：`history.json` 存的是执行那一刻的完整快照（`Launch` 里是那条
    /// `.lnk` 的绝对路径）。软件换路径（scoop → 官方版）、升级后旧 lnk 被删，
    /// 历史就成了死链 —— 2026-11-18 实测木机有两条（OBS / DeepSeek Harness）。
    /// 这里按条目**标题**在 `[[apps]]` 里找同名项，换成配置里的 command。
    ///
    /// 只动 `Launch`：`Open` / `OpenUrl` 是用户当时选的**具体路径 / 网址**，
    /// 配置改了也不应该被替换。修过之后两条同名历史（`obs` 与 `OBS`）
    /// action 会变成同一个，调用方的去重会自然合并它们。
    ///
    /// 返回是否改过（调用方想先重算副标题时用）。
    pub fn rebind_launch(&mut self, apps: &[crate::config::AppEntry]) -> bool {
        let (command, elevated) = match &self.action {
            Action::Launch {
                command, elevated, ..
            } => (command.clone(), *elevated),
            _ => return false,
        };
        // 打不开才修：`resolve_executable` 会先看文件、再搜 PATH，
        // 不存在的同一条只要一次 stat，几十条历史总共也就几毫秒
        if crate::util::resolve_executable(&command).is_some() {
            return false;
        }
        let Some(entry) = apps.iter().find(|entry| entry.name == self.title()) else {
            return false;
        };
        self.action = Action::Launch {
            command: entry.command.clone(),
            args: entry.args.clone(),
            elevated,
        };
        true
    }

    pub fn new(kind: Kind, columns: Vec<String>, action: Action) -> Self {
        Item {
            kind,
            columns,
            action,
            control: Control::Run,
        }
    }

    /// 带交互类型的条目（`:set` 用）
    pub fn with_control(
        kind: Kind,
        columns: Vec<String>,
        action: Action,
        control: Control,
    ) -> Self {
        Item {
            kind,
            columns,
            action,
            control,
        }
    }

    /// 第一列（标题）
    pub fn title(&self) -> &str {
        self.columns.first().map(String::as_str).unwrap_or("")
    }

    /// 把旧的 web 快照列修成当前布局：三列里的第二列从「域名」换成完整 URL。
    ///
    /// 收藏 / 历史里存的是当时的列文本，[`providers::web`] 改过列布局之后
    /// 老快照还写着 `host`。这里懒修正（不碰磁盘，下次保存时自然写回）。
    ///
    /// 只动三列的快照：两列的是 `:web` 直开条目（第二列是「直接打开」），
    /// 已经写着完整 URL 的新快照也保持不动。
    pub fn normalize_web(&mut self) {
        if self.kind != Kind::Web || self.columns.len() != 3 {
            return;
        }
        let Action::OpenUrl(url) = &self.action else {
            return;
        };
        if self.columns[1] != *url {
            self.columns[1] = url.clone();
        }
    }

    /// 第二列（副标题）
    pub fn subtitle(&self) -> &str {
        self.columns.get(1).map(String::as_str).unwrap_or("")
    }

    /// 详细信息模式下额外显示的一行：完整的网址 / 路径 / 命令行。
    ///
    /// 已经出现在列里的内容不重复显示（比如 app 的命令行本来就在第二列）。
    pub fn detail_line(&self) -> Option<String> {
        let text = match &self.action {
            Action::Open(path) | Action::Reveal(path) => path.display().to_string(),
            Action::OpenUrl(url) => url.clone(),
            Action::Launch { command, args, .. } => {
                if args.is_empty() {
                    command.clone()
                } else {
                    format!("{command} {}", args.join(" "))
                }
            }
            Action::RunCommand { command, .. } => command.clone(),
            Action::LaunchInTerminal { command, dir } => match dir {
                Some(dir) => format!("{command} · {}", dir.display()),
                None => command.clone(),
            },
            Action::OpenInEditor { file, line } => format!("{}:{line}", file.display()),
            Action::CreateBlogPost { path, .. } => path.display().to_string(),
            Action::BlogAdmin { dir, url } => format!("pnpm admin · {} · {url}", dir.display()),
            Action::BlogPreview { dir, url } => format!("pnpm server · {} · {url}", dir.display()),
            Action::ServeStop { port, .. } => crate::i18n::serve_stop_detail(*port),
            Action::ServeStopAll { targets } => {
                let ports: Vec<String> = targets.iter().map(|t| format!(":{}", t.port)).collect();
                crate::i18n::serve_stop_detail_all(&ports.join(", "))
            }
            Action::SetControl { id, value } => format!("{id} = {value}"),
            Action::FillInput(_) => return None,
        };

        if text.is_empty() || self.columns.iter().any(|column| column == &text) {
            return None;
        }
        Some(text)
    }

    /// 从一个文件系统路径构造条目（Everything 的结果走这里）
    pub fn from_path(path: PathBuf) -> Self {
        let is_dir = path.is_dir();
        let title = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let subtitle = path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        Item::new(
            if is_dir { Kind::Dir } else { Kind::File },
            vec![title, subtitle],
            Action::Open(path),
        )
    }
}

/// 一个功能模块
pub trait Provider: Send {
    /// 触发关键字（`:` 之后输入的第一个词）
    fn keyword(&self) -> &str;
    /// 一句话描述，显示在界面上
    fn description(&self) -> &'static str;
    /// 查询。**在后台线程里调用**，可以放心做阻塞 IO。
    ///
    /// - `args`：关键字后面（空格之后）的内容
    /// - `flags`：写在关键字上的修饰符，如 `:run:admin ipconfig` 里的 `admin`
    fn query(&self, args: &str, flags: &[String]) -> Vec<Item>;

    /// 渐进式查询（供 GUI/TUI worker 线程使用）。
    ///
    /// 默认直接调同步 [`Self::query`] 发一次结果；慢状态 provider（如 `@set`）可覆写它，
    /// 先立即下发占位列表，再在独立线程里探测完状态后补发更新。
    fn query_progressive(&self, args: &str, flags: &[String], stream: QueryStream) {
        let items = self.query(args, flags);
        stream.send(items, false);
    }

    /// 这一组结果有几列、各自怎么分宽度（见 [`Column`]）
    fn columns(&self) -> &'static [Column] {
        DEFAULT_COLUMNS
    }

    /// 这一组结果的行宽怎么算（见 [`RowLayout`]）。
    ///
    /// 默认排成对齐的表；只有内容混装的列表（开屏：收藏 + 历史 + 设置 +
    /// 会话什么都有）才用 [`RowLayout::Natural`]，让每段按自己的长度排。
    fn layout(&self) -> RowLayout {
        RowLayout::Aligned
    }

    /// 这个 provider 认识的 `:flag` 修饰符（只用于输入补全，解析仍走 [`KNOWN_FLAGS`]）。
    ///
    /// 给空表示它不认任何修饰符（例如 `:ev`）。
    fn flags(&self) -> &'static [&'static str] {
        &[]
    }

    /// 要不要出现在 `@` 的命令列表里（默认要）。
    ///
    /// 不影响解析：返回 `false` 只是不占命令列表的一行，`@hist` 照样能用。
    /// 用在「有用但不需要摆到命令列表上」的 provider（目前只有 `hist`，2026-11-19）。
    fn listed(&self) -> bool {
        true
    }
}

/// 主线程只需要知道 provider 的元信息（真正的 provider 在 worker 线程里）
pub struct ProviderInfo {
    pub keyword: String,
    pub description: String,
    /// 该 provider 支持的 `:flag` 修饰符（补全用）
    pub flags: &'static [&'static str],
}

impl ProviderInfo {
    /// 输入的词是否命中这个 provider
    pub fn matches(&self, word: &str) -> bool {
        self.keyword == word
    }
}

/// 注册所有 provider（顺序 = 界面上的优先级）
pub fn build(cfg: &Config) -> Vec<Box<dyn Provider>> {
    let mut list: Vec<Box<dyn Provider>> = Vec::new();
    let apps = std::sync::Arc::new(apps::Apps::new(cfg));
    list.push(Box::new(apps.clone()));
    // 默认搜索：应用 + 历史混排（与 app 共用同一份应用列表）
    list.push(Box::new(all::All::new(apps, cfg)));
    if let Some(ev) = everything::Everything::new(cfg) {
        list.push(Box::new(ev));
    }
    list.push(Box::new(go::Go::new(cfg)));
    list.push(Box::new(web::Web::new(cfg)));
    list.push(Box::new(hist::Hist::new(cfg)));
    list.push(Box::new(blog::Blog::new(cfg)));
    list.push(Box::new(favorites::Favorites::new(cfg)));
    list.push(Box::new(config_items::ConfigItems));
    list.push(Box::new(switch::Switch));

    // 开屏内容（收藏 + 最近命令）：没有关键字，所以不进命令列表
    list.push(Box::new(home::Home::new(cfg)));

    // 命令列表放在最后：它要把前面所有 provider 的关键字列出来
    let metas = list
        .iter()
        .filter(|p| p.keyword() != home::KEYWORD && p.listed())
        .map(|p| commands::Meta {
            keyword: p.keyword().to_string(),
            description: p.description().to_string(),
        })
        .collect();
    list.push(Box::new(commands::Commands::new(metas, cfg)));

    list
}

pub fn infos(providers: &[Box<dyn Provider>]) -> Vec<ProviderInfo> {
    providers
        .iter()
        .map(|p| ProviderInfo {
            keyword: p.keyword().to_string(),
            description: p.description().to_string(),
            flags: p.flags(),
        })
        .collect()
}

/// 命令列表 provider 在 `infos` 里的下标
pub fn commands_index(infos: &[ProviderInfo]) -> Option<usize> {
    infos
        .iter()
        .position(|info| info.keyword == commands::KEYWORD)
}

/// 认得的修饰符。不在这个列表里的修饰符内容会被当成**参数**。
///
/// 各 provider 只解释自己关心的那几个（`admin` 提权、`bg` 后台、
/// `week`/`month`/`all` 时间范围、`url` 直接打开网址）。
/// 相对时间（`刚刚` / `5m` / `3h` / `2d`）—— 列表的「多久以前」那一列。
///
/// 原先在 `providers/pi.rs` 里，删除 `@pi` 后 blog 还在用，搬到模块根。
pub(crate) fn age(mtime: std::time::SystemTime) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(mtime)
        .unwrap_or_default()
        .as_secs();
    match secs {
        0..=59 => crate::i18n::age_now().to_string(),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86399 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

pub const KNOWN_FLAGS: &[&str] = &[
    "admin", "week", "month", "all", "url", "title", "yazi", "pi", "code", "new", "manage",
    "stop",
];

/// 输入行的解析结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// 不带 `:` 前缀：整行交给默认 provider 当搜索词
    Default,
    /// 命中了命令，`args` 已经去掉前缀和关键字
    Command {
        provider: usize,
        flags: Vec<String>,
        args: String,
    },
    /// `:` 开头但没命中命令 → 显示命令列表（`query` = 已经输入的部分）
    CommandList { query: String },
}

/// 解析输入行。
///
/// - 不以 `:` 开头 → [`Parsed::Default`]（整行是默认 provider 的搜索词）
/// - `:` 后面没有内容 → [`Parsed::CommandList`]
/// - `:app code` / `:run:admin ipconfig` → [`Parsed::Command`]
/// - `:xxx` 没命中任何命令 → [`Parsed::CommandList`]，列出近似命令
pub fn parse(infos: &[ProviderInfo], line: &str, prefix: char) -> Parsed {
    // 空输入（开屏）就是命令列表
    if line.trim().is_empty() {
        return Parsed::CommandList {
            query: String::new(),
        };
    }

    let Some(rest) = line.strip_prefix(prefix) else {
        return Parsed::Default;
    };

    let head_end = rest.find(' ').unwrap_or(rest.len());
    let head = &rest[..head_end];
    if head.is_empty() {
        return Parsed::CommandList {
            query: String::new(),
        };
    }

    // 修饰符分隔符：命令前缀本身，或者 `:`（两种写法都接受）
    let mut pieces = head.split([prefix, ':']);
    let keyword = pieces.next().unwrap_or("");
    let mut flags: Vec<String> = Vec::new();
    let mut inline_args: Vec<String> = Vec::new();
    for piece in pieces.filter(|piece| !piece.is_empty()) {
        let lowered = piece.to_ascii_lowercase();
        if KNOWN_FLAGS.contains(&lowered.as_str()) {
            flags.push(lowered);
        } else {
            inline_args.push(piece.to_string());
        }
    }

    let Some(index) = infos.iter().position(|info| info.matches(keyword)) else {
        return Parsed::CommandList {
            query: head.to_string(),
        };
    };

    let mut args = inline_args.join(" ");
    if rest.len() > head_end {
        let tail = &rest[head_end + 1..];
        if !args.is_empty() && !tail.is_empty() {
            args.push(' ');
        }
        args.push_str(tail);
    }

    Parsed::Command {
        provider: index,
        flags,
        args,
    }
}

/// 输入里「命令前缀」的结束位置（字节下标），用于高亮。
///
/// `:run:admin ipconfig` → 高亮 `:run:admin`；`:` / `:xx`（命令列表）→ 整行高亮。
pub fn prefix_end(line: &str, prefix: char) -> Option<usize> {
    let rest = line.strip_prefix(prefix)?;
    let head_end = rest.find(' ').unwrap_or(rest.len());
    Some(prefix.len_utf8() + head_end)
}

// ---------------------------------------------------------------------------
// 后台查询线程
// ---------------------------------------------------------------------------

pub enum Cmd {
    Query {
        generation: u64,
        provider: usize,
        args: String,
        flags: Vec<String>,
    },
    /// 开关 / 选项 / 数值的写操作（可能跑几百毫秒的脚本，放 worker 里）
    Apply { generation: u64, action: Action },
}

pub enum Evt {
    Results {
        generation: u64,
        items: Vec<Item>,
        columns: &'static [Column],
        layout: RowLayout,
        /// 渐进回填更新时保持当前选中项，避免把用户光标重置回第一行
        keep_selection: bool,
    },
    /// 写操作完成（`Err` 里是要显示在状态栏的错误）
    Applied {
        generation: u64,
        result: Result<String, String>,
    },
}

/// 渐进查询的下发通道（可跨线程 `Clone` 到后台探测线程）
#[derive(Clone)]
pub struct QueryStream {
    pub generation: u64,
    pub latest_gen: Arc<AtomicU64>,
    pub columns: &'static [Column],
    pub layout: RowLayout,
    pub evt_tx: Sender<Evt>,
}

impl QueryStream {
    pub fn is_current(&self) -> bool {
        self.latest_gen.load(Ordering::Acquire) == self.generation
    }

    pub fn send(&self, items: Vec<Item>, keep_selection: bool) -> bool {
        if !self.is_current() {
            return false;
        }
        self.evt_tx
            .send(Evt::Results {
                generation: self.generation,
                items,
                columns: self.columns,
                layout: self.layout,
                keep_selection,
            })
            .is_ok()
    }
}

/// 单线程 worker：串行执行查询，并且**只执行排到最前面的那一条**，
/// 这样快速打字时不会堆积一堆 `es.exe` 进程。
pub fn spawn_worker(providers: Vec<Box<dyn Provider>>) -> (Sender<Cmd>, Receiver<Evt>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
    let (evt_tx, evt_rx) = mpsc::channel::<Evt>();
    let latest_gen = Arc::new(AtomicU64::new(0));

    thread::spawn(move || {
        while let Ok(first) = cmd_rx.recv() {
            // 清空队列：`Apply` 必须一条条执行（不能丢），查询只保留最后一条，
            // 这样快速打字不会堆积一堆 `es.exe`。
            let mut latest_query = None;
            let mut queued = Some(first);
            while let Some(cmd) = queued {
                match cmd {
                    Cmd::Apply { generation, action } => {
                        let result =
                            crate::exec::run(&action).map_err(|error| format!("{error:#}"));
                        if evt_tx.send(Evt::Applied { generation, result }).is_err() {
                            return; // 主线程已退出
                        }
                    }
                    query @ Cmd::Query { .. } => latest_query = Some(query),
                }
                queued = cmd_rx.try_recv().ok();
            }

            let Some(Cmd::Query {
                generation,
                provider,
                args,
                flags,
            }) = latest_query
            else {
                continue;
            };

            latest_gen.store(generation, Ordering::Release);

            if let Some(p) = providers.get(provider) {
                let stream = QueryStream {
                    generation,
                    latest_gen: latest_gen.clone(),
                    columns: p.columns(),
                    layout: p.layout(),
                    evt_tx: evt_tx.clone(),
                };
                p.query_progressive(&args, &flags, stream);
            } else if evt_tx
                .send(Evt::Results {
                    generation,
                    items: Vec::new(),
                    columns: DEFAULT_COLUMNS,
                    layout: RowLayout::Aligned,
                    keep_selection: false,
                })
                .is_err()
            {
                break; // 主线程已退出
            }
        }
    });

    (cmd_tx, evt_rx)
}

/// 按前缀过滤候选（前缀匹配优先，其次模糊匹配）。补全和命令列表共用。
pub fn match_prefix<'a>(candidates: impl IntoIterator<Item = &'a str>, query: &str) -> Vec<String> {
    let query = query.trim();
    if query.is_empty() {
        return candidates.into_iter().map(str::to_string).collect();
    }
    let lowered = query.to_lowercase();

    let mut hits: Vec<(i64, String)> = Vec::new();
    let matcher = SkimMatcherV2::default();
    for candidate in candidates {
        let lower = candidate.to_lowercase();
        let score = if lower.starts_with(&lowered) {
            1000 - (lower.len() as i64)
        } else if let Some(score) = matcher.fuzzy_match(&lower, &lowered) {
            score
        } else {
            continue;
        };
        hits.push((score, candidate.to_string()));
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_entry(name: &str, command: &str) -> crate::config::AppEntry {
        crate::config::AppEntry {
            name: name.to_string(),
            command: command.to_string(),
            args: Vec::new(),
            keywords: Vec::new(),
            icon: None,
        }
    }

    fn launch_item(title: &str, command: &str) -> Item {
        Item::new(
            Kind::App,
            vec![title.to_string(), "obs64.exe".to_string()],
            Action::Launch {
                command: command.to_string(),
                args: Vec::new(),
                elevated: false,
            },
        )
    }

    #[test]
    fn rebind_dead_launch_to_same_titled_config_entry() {
        // 历史里指向已被删掉的 Scoop 版 lnk（2026-11-18 本机实况）
        let mut item = launch_item("OBS Studio", r"C:\gone\Scoop Apps\OBS Studio.lnk");
        let apps = vec![app_entry("OBS Studio", r"C:\good\OBS Studio.lnk")];

        assert!(item.rebind_launch(&apps), "死链应该被回填");
        match &item.action {
            Action::Launch { command, .. } => assert_eq!(command, r"C:\good\OBS Studio.lnk"),
            other => panic!("不该变成 {other:?}"),
        }
    }

    #[test]
    fn rebind_leaves_working_and_non_launch_items_alone() {
        let apps = vec![app_entry("wt", "wt")];
        // 1) 能解析的不动
        let mut working = launch_item("wt", "wt");
        assert!(!working.rebind_launch(&apps));

        // 2) 同名配置项不存在的也不动（文件真的没了，回填也救不了）
        let mut orphan = launch_item("Nothing Here", r"C:\gone\nothing.exe");
        assert!(!orphan.rebind_launch(&apps));

        // 3) 非 Launch 不动：Open 是用户当时选的**具体路径**
        let mut opened = Item::new(
            Kind::Dir,
            vec!["Downloads".to_string()],
            Action::Open(PathBuf::from(r"C:\gone")),
        );
        assert!(!opened.rebind_launch(&apps));
    }

    fn infos() -> Vec<ProviderInfo> {
        ["app", "ev", "web", ":"]
            .into_iter()
            .map(|keyword| ProviderInfo {
                keyword: keyword.to_string(),
                description: String::new(),
                flags: &[],
            })
            .collect()
    }

    #[test]
    fn parses_commands() {
        let infos = infos();
        assert_eq!(parse(&infos, "code", ':'), Parsed::Default);
        assert_eq!(
            parse(&infos, "", ':'),
            Parsed::CommandList {
                query: String::new()
            }
        );
        assert_eq!(
            parse(&infos, ":app code", ':'),
            Parsed::Command {
                provider: 0,
                flags: vec![],
                args: "code".to_string()
            }
        );
        assert_eq!(
            parse(&infos, ":app", ':'),
            Parsed::Command {
                provider: 0,
                flags: vec![],
                args: String::new()
            }
        );
        assert_eq!(
            parse(&infos, ":run", ':'),
            Parsed::CommandList {
                query: "run".to_string()
            }
        );
        assert_eq!(
            parse(&infos, ":", ':'),
            Parsed::CommandList {
                query: String::new()
            }
        );
        assert_eq!(
            parse(&infos, ":nope", ':'),
            Parsed::CommandList {
                query: "nope".to_string()
            }
        );

        // 前缀可以配置成别的字符
        assert_eq!(
            parse(&infos, "@app code", '@'),
            Parsed::Command {
                provider: 0,
                flags: vec![],
                args: "code".to_string()
            }
        );
        assert_eq!(parse(&infos, "@app code", ':'), Parsed::Default);
    }

    #[test]
    fn prefix_highlight() {
        assert_eq!(prefix_end(":app code", ':'), Some(4));
        assert_eq!(prefix_end(":app", ':'), Some(4));
        assert_eq!(prefix_end("code", ':'), None);
        assert_eq!(prefix_end("@app code", '@'), Some(4));
    }

    #[test]
    fn prefix_matching_prefers_prefix() {
        let hits = match_prefix(["app", "everything", "web"], "e");
        assert_eq!(hits.first().map(String::as_str), Some("everything"));
    }

    #[test]
    fn control_adjusts_values() {
        let mut toggle = Control::Toggle { value: false };
        assert!(toggle.adjust(1));
        assert_eq!(toggle.label(), "开");
        assert!(!toggle.adjust(0));

        let mut choice = Control::Choice {
            options: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            index: 0,
        };
        assert!(choice.adjust(-1));
        assert_eq!(choice.label(), "c");
        assert!(choice.adjust(1));
        assert_eq!(choice.label(), "a");

        let mut number = Control::Number {
            value: 95,
            min: 0,
            max: 100,
            step: 10,
            suffix: "%".to_string(),
        };
        assert!(number.adjust(1));
        assert_eq!(number.label(), "100%"); // 夹到 max
        assert!(number.adjust(-2));
        assert_eq!(number.label(), "80%");

        assert!(!Control::Unavailable.adjust(1));
        assert!(!Control::Run.adjust(1));
    }

    #[test]
    fn kind_carries_its_own_column_spec() {
        // 版式挂在内容类型上：混装列表里靠它逐行排版
        assert_eq!(Kind::Web.columns(), Some(web::COLUMNS));
        assert_eq!(Kind::Setting.columns(), Some(config_items::COLUMNS));
        assert_eq!(Kind::Help.columns(), Some(commands::COLUMNS));
        assert_eq!(Kind::History.columns(), Some(home::COLUMNS));
        // app / file / dir / clean 用列表级默认
        assert_eq!(Kind::App.columns(), None);
        assert_eq!(Kind::File.columns(), None);
    }

    #[test]
    fn normalize_web_fixes_the_old_host_column() {
        // 旧快照：标题 / 域名 / 次数
        let mut item = Item::new(
            Kind::Web,
            vec![
                "呜云 · 博客管理".to_string(),
                "127.0.0.1:5173".to_string(),
                "20 次".to_string(),
            ],
            Action::OpenUrl("http://127.0.0.1:5173/".to_string()),
        );
        item.normalize_web();
        assert_eq!(item.columns[1], "http://127.0.0.1:5173/");
        assert_eq!(item.columns[0], "呜云 · 博客管理", "标题不能被改");

        // 直开条目的两列（第二列是「直接打开」）不能被当成旧布局
        let mut direct = Item::new(
            Kind::Web,
            vec!["https://a.example".to_string(), "直接打开".to_string()],
            Action::OpenUrl("https://a.example".to_string()),
        );
        direct.normalize_web();
        assert_eq!(direct.columns[1], "直接打开");

        // 非 web 条目一动不动
        let mut file = Item::new(
            Kind::File,
            vec!["a.txt".to_string(), "C:/tmp".to_string(), "x".to_string()],
            Action::Open(PathBuf::from("C:/tmp/a.txt")),
        );
        file.normalize_web();
        assert_eq!(file.columns[1], "C:/tmp");
    }
}
