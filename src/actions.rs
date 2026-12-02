//! `actions.toml`：把开关 / 选项 / 数值做成配置驱动。
//!
//! 每个条目是一组命令：
//!
//! - `get` 读当前值（stdout 第一行，去掉首尾空白）
//! - `toggle` 用 `on` / `off` 两个命令写
//! - `choice` / `number` 用 `set`（`{value}` 会替换成实际值）
//!
//! 命令统一走 `cmd /C`，在 worker 线程里执行并带超时；写命令还会把目标值
//! 放到环境变量 `TUPA_VALUE` 里（内置脚本靠它取参数）。
//!
//! 内置了两项**不需要管理员权限**的开关：深色模式、屏幕亮度。
//! 用户 `~/.config/tupa-launcher/actions.toml` 里同 id 的条目会覆盖内置项。

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config;
use crate::i18n;
use crate::providers::Control;

/// 写命令能读到的环境变量名
pub const ENV_VALUE: &str = "TUPA_VALUE";

/// 单条脚本的默认最长执行时间。
///
/// 只够「读一下状态」的：`get` 在每次打开 `:set` 时都要跑一遍，
/// 卡住的条目不能把面板拖着一起等。
const TIMEOUT: Duration = Duration::from_secs(5);

/// `kind = "action"` 的默认上限：这类条目是「真的干一件事」，本来就慢。
///
/// Clash 订阅更新 = 下载 + 覆盖两个 yaml + 停进程 + 等 800ms + 起进程 + 等 2s，
/// 固定开销就 ~3s，碰上慢网 5s 必然报「执行超时」。
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// 慢项状态缓存的新鲜度阈值（打字过滤 `@set 关键词` 时直接复用，免得每击重跑 PowerShell）
const CACHE_FRESH: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct CachedControl {
    control: Control,
    fetched_at: Instant,
}

fn cache() -> &'static Mutex<HashMap<String, CachedControl>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedControl>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 查缓存的状态，返回 `(Control, 是否仍在新鲜期内)`。
pub fn cached_control(id: &str) -> Option<(Control, bool)> {
    let map = cache().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.get(id)?;
    Some((entry.control.clone(), entry.fetched_at.elapsed() < CACHE_FRESH))
}

fn store_cache(id: &str, control: &Control) {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        id.to_string(),
        CachedControl {
            control: control.clone(),
            fetched_at: Instant::now(),
        },
    );
}

/// 写完某项后清掉它的缓存，保证马上能重探最新状态
pub fn invalidate_cache(id: &str) {
    let mut map = cache().lock().unwrap_or_else(|e| e.into_inner());
    map.remove(id);
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ActionsFile {
    pub items: Vec<Spec>,
}

/// `actions.toml` 里的一个 `[[items]]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Spec {
    /// 稳定的标识（`SetControl` 靠它找到条目）；不写就用标题
    pub id: Option<String>,
    pub title: String,
    pub subtitle: String,
    /// `toggle` / `choice` / `number`
    pub kind: SpecKind,
    /// 分组（`switch 电源` 可以按它过滤）
    pub group: String,
    /// 读取当前值
    pub get: String,
    /// choice / number 的写命令，`{value}` 替换成实际值
    pub set: Option<String>,
    /// toggle 打开时执行的命令
    pub on: Option<String>,
    /// toggle 关闭时执行的命令
    pub off: Option<String>,
    /// `get` 输出这个字符串算「开」（默认接受 1/true/on/开/enabled）
    pub on_value: Option<String>,
    /// choice 的选项
    pub options: Vec<String>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// 数值型条目的步长
    pub step: Option<i64>,
    pub suffix: String,
    /// 最长执行时间（秒）。不写就按类型默认：
    /// 普通条目 5s、`kind = "action"` 60s（见 [`TIMEOUT`] / [`ACTION_TIMEOUT`]）
    pub timeout: Option<u64>,
}

impl Default for Spec {
    fn default() -> Self {
        Spec {
            id: None,
            title: String::new(),
            subtitle: String::new(),
            kind: SpecKind::Toggle,
            group: String::new(),
            get: String::new(),
            set: None,
            on: None,
            off: None,
            on_value: None,
            options: Vec::new(),
            min: None,
            max: None,
            step: None,
            suffix: String::new(),
            timeout: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SpecKind {
    #[default]
    Toggle,
    Choice,
    Number,
    /// 只读信息 + 一个动作：`get` 输出显示文本，回车执行 `on`（例如「更新订阅」）
    Action,
}

impl Spec {
    pub fn id(&self) -> String {
        self.id.clone().unwrap_or_else(|| self.title.clone())
    }

    fn number_bounds(&self) -> (i64, i64, i64) {
        (
            self.min.unwrap_or(0),
            self.max.unwrap_or(100),
            self.step.unwrap_or(1),
        )
    }

    /// 这个条目一次最长跑多久（`timeout` 优先，否则按类型）
    fn limit(&self) -> Duration {
        self.timeout
            .map(Duration::from_secs)
            .unwrap_or(match self.kind {
                SpecKind::Action => ACTION_TIMEOUT,
                _ => TIMEOUT,
            })
    }
}

/// 从磁盘读用户配置（不存在就只返回内置项）
pub fn load() -> Vec<Spec> {
    let mut list = builtin();
    let Some(path) = path() else {
        return list;
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return list;
    };
    match toml::from_str::<ActionsFile>(&text) {
        Ok(file) => merge(&mut list, file.items),
        Err(error) => {
            eprintln!("解析 {} 失败：{error:#}", path.display());
        }
    }
    list
}

fn path() -> Option<std::path::PathBuf> {
    Some(config::config_dir()?.join("actions.toml"))
}

/// 用户条目覆盖同 id 的内置条目（顺序上用户条目排在后面）
fn merge(list: &mut Vec<Spec>, user: Vec<Spec>) {
    let ids: Vec<String> = user.iter().map(Spec::id).collect();
    list.retain(|spec| !ids.contains(&spec.id()));
    list.extend(user);
}

/// 该条目是否走原生快读（毫秒内返回，无需起 PowerShell / 走后台占位）
pub fn is_fast(spec: &Spec) -> bool {
    is_native_builtin(spec)
}

fn is_native_builtin(spec: &Spec) -> bool {
    let Some(id) = spec.id.as_deref() else {
        return false;
    };
    match id {
        "dark-mode" => spec.get == powershell(DARK_GET),
        "keep-awake" => spec.get == powershell(KEEP_AWAKE_GET),
        "clash-subscription" => spec.get == powershell(CLASH_INFO_GET),
        _ => false,
    }
}

/// 读一个条目当前的状态（失败 = [`Control::Unavailable`]）
pub fn get_control(spec: &Spec) -> Control {
    let control = if is_native_builtin(spec) {
        native_get(spec).unwrap_or(Control::Unavailable)
    } else {
        script_get_control(spec)
    };
    store_cache(&spec.id(), &control);
    control
}

fn script_get_control(spec: &Spec) -> Control {
    let Ok(output) = run_script(&spec.get, None, spec.limit()) else {
        return Control::Unavailable;
    };
    let raw = output.lines().next().unwrap_or("").trim().to_string();

    match spec.kind {
        SpecKind::Toggle => Control::Toggle {
            value: parse_on_value(&raw, spec.on_value.as_deref()),
        },
        SpecKind::Choice => {
            if spec.options.is_empty() {
                return Control::Unavailable;
            }
            let index = spec
                .options
                .iter()
                .position(|option| option.eq_ignore_ascii_case(&raw))
                .unwrap_or(0);
            Control::Choice {
                options: spec.options.clone(),
                index,
            }
        }
        SpecKind::Action => Control::Action { detail: raw },
        SpecKind::Number => {
            let Ok(value) = raw.parse::<i64>() else {
                return Control::Unavailable;
            };
            let (min, max, step) = spec.number_bounds();
            Control::Number {
                value: value.clamp(min, max),
                min,
                max,
                step: step.max(1),
                suffix: spec.suffix.clone(),
            }
        }
    }
}

fn native_get(spec: &Spec) -> Option<Control> {
    match spec.id.as_deref()? {
        "dark-mode" => native_dark_mode(),
        "keep-awake" => native_keep_awake(),
        "clash-subscription" => native_clash_info(),
        _ => None,
    }
}

/// 读 HKCU\...\Personalize\AppsUseLightTheme（0 = 深色模式开）
#[cfg(windows)]
fn native_dark_mode() -> Option<Control> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;

    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut _ as *mut _),
            Some(&mut size),
        )
    };
    status.is_ok().then_some(Control::Toggle { value: value == 0 })
}

#[cfg(not(windows))]
fn native_dark_mode() -> Option<Control> {
    None
}

/// 枚举进程快照查 `nosleep.exe` 是否正在运行
#[cfg(windows)]
fn native_keep_awake() -> Option<Control> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut running = false;
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if name.eq_ignore_ascii_case("nosleep.exe") || name.eq_ignore_ascii_case("nosleep") {
                running = true;
                break;
            }
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snapshot) };
    Some(Control::Toggle { value: running })
}

#[cfg(not(windows))]
fn native_keep_awake() -> Option<Control> {
    None
}

/// 读 `%APPDATA%\mihomo-party\profile.yaml` 解析当前订阅名与更新时间
fn native_clash_info() -> Option<Control> {
    let appdata = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .or_else(dirs::config_dir)?;
    let profile_yaml = appdata.join("mihomo-party").join("profile.yaml");
    let text = std::fs::read_to_string(profile_yaml).ok()?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    let detail = parse_clash_profile_yaml(&text, now_ms)?;
    Some(Control::Action { detail })
}

/// 解析 Clash Party 的 `profile.yaml`：行为与 `scripts/clash_info_get.ps1` 保持一致
fn parse_clash_profile_yaml(text: &str, now_ms: i64) -> Option<String> {
    #[derive(Default)]
    struct ProfileEntry {
        name: String,
        updated: i64,
    }

    let mut current = String::new();
    let mut items: HashMap<String, ProfileEntry> = HashMap::new();
    let mut current_id = String::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_start_matches('\u{feff}');
        let trimmed = line.trim_start();
        if let Some(after_dash) = trimmed.strip_prefix('-')
            && let Some(id_rest) = after_dash.trim_start().strip_prefix("id:")
            && let Some(id) = id_rest.split_whitespace().next()
        {
            current_id = id.to_string();
            items.entry(current_id.clone()).or_default();
        } else if !current_id.is_empty()
            && line.len() > trimmed.len()
            && let Some(rest) = trimmed.strip_prefix("name:")
        {
            if let Some(entry) = items.get_mut(&current_id) {
                entry.name = rest.trim().to_string();
            }
        } else if !current_id.is_empty()
            && line.len() > trimmed.len()
            && let Some(rest) = trimmed.strip_prefix("updated:")
        {
            if let Ok(ts) = rest.trim().parse::<i64>()
                && let Some(entry) = items.get_mut(&current_id)
            {
                entry.updated = ts;
            }
        } else if let Some(rest) = line.strip_prefix("current:")
            && let Some(id) = rest.split_whitespace().next()
        {
            current = id.to_string();
        }
    }

    if current.is_empty() {
        return None;
    }
    let entry = items.get(&current)?;
    let name = if entry.name.is_empty() {
        current.as_str()
    } else {
        entry.name.as_str()
    };
    if entry.updated <= 0 {
        return Some(format!("{name} · 从未更新"));
    }
    let span_ms = now_ms - entry.updated;
    let minutes = span_ms as f64 / 60_000.0;
    let hours = span_ms as f64 / 3_600_000.0;
    let days = span_ms as f64 / 86_400_000.0;
    let age = if minutes < 1.0 {
        "刚刚".to_string()
    } else if hours < 1.0 {
        format!("{:.0} 分钟前", minutes)
    } else if days < 1.0 {
        format!("{:.0} 小时前", hours)
    } else {
        format!("{:.0} 天前", days)
    };
    Some(format!("{name} · {age}"))
}

/// 把某个条目设成新值。`value` 对 toggle 是 `"on"` / `"off"`，
/// 对 choice 是选项文本，对 number 是数字字符串。
pub fn apply(id: &str, value: &str) -> Result<String> {
    let Some(spec) = load().into_iter().find(|spec| spec.id() == id) else {
        bail!("{}", i18n::action_not_found(id));
    };

    let command = match spec.kind {
        SpecKind::Toggle => {
            let on = parse_on(value);
            let picked = if on {
                spec.on.as_ref().or(spec.set.as_ref())
            } else {
                spec.off.as_ref().or(spec.set.as_ref())
            };
            picked.cloned()
        }
        SpecKind::Choice | SpecKind::Number => spec.set.as_ref().map(|set| substitute(set, value)),
        SpecKind::Action => spec.on.as_ref().or(spec.set.as_ref()).cloned(),
    };

    let Some(command) = command else {
        bail!("{}", i18n::action_no_set(&spec.title));
    };

    let output = run_script(&command, Some(value), spec.limit())?;
    invalidate_cache(&spec.id());
    // 动作类条目直接用脚本最后一行当提示（例如「已更新并重启 Clash Party」）
    if spec.kind == SpecKind::Action {
        let message = output.lines().last().unwrap_or("").trim().to_string();
        return Ok(if message.is_empty() {
            i18n::control_applied(&spec.title, "")
        } else {
            message
        });
    }
    Ok(i18n::control_applied(&spec.title, &spec.kind.label(value)))
}

impl SpecKind {
    /// 写完成之后状态栏里的值文本
    fn label(self, value: &str) -> String {
        match self {
            SpecKind::Action => String::new(),
            SpecKind::Toggle => {
                if parse_on(value) {
                    i18n::control_on().to_string()
                } else {
                    i18n::control_off().to_string()
                }
            }
            SpecKind::Choice | SpecKind::Number => value.to_string(),
        }
    }
}

/// `get` 输出 / 写命令的参数是否表示「开」
pub fn parse_on_value(raw: &str, on_value: Option<&str>) -> bool {
    if let Some(on_value) = on_value {
        return raw.eq_ignore_ascii_case(on_value.trim());
    }
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes" | "enabled" | "开" | "开启" | "启用"
    )
}

fn parse_on(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "on" | "yes" | "开" | "开启" | "启用"
    )
}

fn substitute(template: &str, value: &str) -> String {
    template.replace("{value}", value)
}

/// 跑一条命令，返回 stdout（已 trim）。失败 / 超时会带第一行 stderr。
/// 从 `powershell ... -EncodedCommand <base64>` 里取出 base64；不是这个格式就返回 None。
fn encoded_command(command: &str) -> Option<&str> {
    let (_, encoded) = command.rsplit_once(" -EncodedCommand ")?;
    if encoded.is_empty()
        || !encoded
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
    {
        return None;
    }
    Some(encoded)
}

/// 报错里显示的命令。`-EncodedCommand` 的 base64 一屏装不下，
/// 直接甩给用户只能看到 `powershell -NoProfile -NonInteract ...`，看不出是哪个条目。
fn display_command(command: &str) -> &str {
    if encoded_command(command).is_some() {
        "powershell -NoProfile -NonInteractive -EncodedCommand …"
    } else {
        command
    }
}

/// 跑一条脚本并等它结束。`limit` 是这条脚本的最长执行时间
/// （默认值见 [`Spec::limit`]：普通条目 5s、动作类 60s）。
pub fn run_script(command: &str, value: Option<&str>, limit: Duration) -> Result<String> {
    if command.trim().is_empty() {
        bail!("{}", i18n::action_empty_command());
    }

    // 内置 PowerShell 用 `-EncodedCommand`：直接启动 powershell，绕开 `cmd /C`
    // 的 8191 字符命令行限制（长脚本的 base64 很容易超）。用户命令仍然走 cmd。
    let mut cmd = if let Some(encoded) = encoded_command(command) {
        let mut cmd = Command::new("powershell.exe");
        cmd.arg("-NoProfile")
            .arg("-NonInteractive")
            .arg("-EncodedCommand")
            .arg(encoded);
        cmd
    } else {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/C").arg(command);
        cmd
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(value) = value {
        cmd.env(ENV_VALUE, value);
    }
    crate::util::hide_window(&mut cmd);

    let mut child = cmd
        .spawn()
        .with_context(|| i18n::cannot("执行", "run", display_command(command)))?;

    // 管道必须同时读：输出多了会写满管道把子进程卡住
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut stdout) = stdout {
            use std::io::Read;
            let _ = stdout.read_to_end(&mut buffer);
        }
        buffer
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut stderr) = stderr {
            use std::io::Read;
            let _ = stderr.read_to_end(&mut buffer);
        }
        buffer
    });

    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error)
                    .with_context(|| i18n::cannot("执行", "run", display_command(command)));
            }
        }
        if Instant::now() >= deadline {
            // 只 TerminateProcess 靠不住：powershell 底下的下载、
            // 它刚拉起的应用会留下来继续跑（甚至接着写 yaml）—— `taskkill /T` 连子孙一起收
            let _ = crate::serve::kill_pid(child.id());
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{}",
                i18n::script_timeout(display_command(command), limit.as_secs())
            );
        }
        std::thread::sleep(Duration::from_millis(30));
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();

    if !status.success() {
        let text = crate::util::decode_output(&stderr);
        let first = text.lines().next().unwrap_or("").trim();
        bail!("{}", i18n::script_failed(display_command(command), first));
    }

    Ok(crate::util::decode_output(&stdout).trim().to_string())
}

// ---------------------------------------------------------------------------
// 内置条目（都不需要管理员权限）
// ---------------------------------------------------------------------------

fn builtin() -> Vec<Spec> {
    let battery = |body: &str| powershell(&format!("{BATTERY_BOOTSTRAP}{body}"));

    vec![
        Spec {
            id: Some("dark-mode".to_string()),
            title: i18n::action_dark_mode().to_string(),
            subtitle: i18n::action_appearance().to_string(),
            kind: SpecKind::Toggle,
            group: i18n::action_group_appearance().to_string(),
            get: powershell(DARK_GET),
            on: Some(powershell(DARK_ON)),
            off: Some(powershell(DARK_OFF)),
            on_value: Some("0".to_string()),
            ..Spec::default()
        },
        Spec {
            id: Some("battery-care".to_string()),
            title: i18n::action_battery_care().to_string(),
            subtitle: "Lenovo Vantage".to_string(),
            kind: SpecKind::Toggle,
            group: i18n::action_group_power().to_string(),
            get: battery(BATTERY_GET_BODY),
            on: Some(battery(BATTERY_ON_BODY)),
            off: Some(battery(BATTERY_OFF_BODY)),
            on_value: Some("Storage".to_string()),
            ..Spec::default()
        },
        Spec {
            id: Some("energy-saver".to_string()),
            // Lenovo 的「静音省电」和 Windows 的 Energy Saver 合成一个开关：
            // 打开 = 两个都开，关闭 = Vantage 回智能模式 + Energy Saver 关掉
            title: i18n::action_energy_saver().to_string(),
            subtitle: "Lenovo Vantage + Windows".to_string(),
            kind: SpecKind::Toggle,
            group: i18n::action_group_power().to_string(),
            get: powershell(&format!(
                "{VANTAGE_POWER_BOOTSTRAP}{ENERGY_SAVER_GET_COMBINED}"
            )),
            on: Some(powershell(&format!(
                "{VANTAGE_POWER_BOOTSTRAP}{ENERGY_SAVER_BOOTSTRAP}{ENERGY_SAVER_VANTAGE_ON}{ENERGY_SAVER_ON_BODY}"
            ))),
            off: Some(powershell(&format!(
                "{VANTAGE_POWER_BOOTSTRAP}{ENERGY_SAVER_BOOTSTRAP}{ENERGY_SAVER_VANTAGE_OFF}{ENERGY_SAVER_OFF_BODY}"
            ))),
            on_value: Some("on".to_string()),
            ..Spec::default()
        },
        Spec {
            id: Some("keep-awake".to_string()),
            title: i18n::action_keep_awake().to_string(),
            subtitle: "nosleep".to_string(),
            kind: SpecKind::Toggle,
            group: i18n::action_group_power().to_string(),
            get: powershell(KEEP_AWAKE_GET),
            on: Some(powershell(KEEP_AWAKE_ON)),
            off: Some(powershell(KEEP_AWAKE_OFF)),
            on_value: Some("on".to_string()),
            ..Spec::default()
        },
        Spec {
            id: Some("clash-subscription".to_string()),
            title: i18n::action_clash_subscription().to_string(),
            subtitle: "Clash Party".to_string(),
            kind: SpecKind::Action,
            group: i18n::action_group_network().to_string(),
            get: powershell(CLASH_INFO_GET),
            on: Some(powershell(CLASH_UPDATE)),
            ..Spec::default()
        },
        Spec {
            id: Some("brightness".to_string()),
            title: i18n::action_brightness().to_string(),
            subtitle: i18n::action_display().to_string(),
            kind: SpecKind::Number,
            group: i18n::action_group_display().to_string(),
            get: powershell(BRIGHTNESS_GET),
            set: Some(powershell(BRIGHTNESS_SET)),
            min: Some(0),
            max: Some(100),
            step: Some(10),
            suffix: "%".to_string(),
            ..Spec::default()
        },
    ]
}

fn powershell(script: &str) -> String {
    format!(
        "powershell -NoProfile -NonInteractive -EncodedCommand {}",
        base64_utf16le(script)
    )
}

/// PowerShell 的 `-EncodedCommand` 要求 UTF-16LE + base64。
/// 自己编码可以绕开 `cmd /C` 的引号 / 管道转义地狱。
fn base64_utf16le(text: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = text
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();

    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

const DARK_GET: &str = include_str!("scripts/dark_get.ps1");

const DARK_ON: &str = include_str!("scripts/dark_on.ps1");

const DARK_OFF: &str = include_str!("scripts/dark_off.ps1");

const BRIGHTNESS_GET: &str = include_str!("scripts/brightness_get.ps1");

const BRIGHTNESS_SET: &str = include_str!("scripts/brightness_set.ps1");

// ---------------------------------------------------------------------------
// 电池养护模式：直接调 Vantage 的 IdeaBatteryAgent.dll（不需要管理员）
//
// ThinkBook / IdeaPad 的养护模式在 Windows 下只由 Vantage 驱动控制，
// WMI（root\wmi）和 BIOS 设置里都没有。Vantage 的 Addin 进程已经在跑，
// 它的托管程序集提供了 Get/SetBatteryChargeMode，反射调用即可。
// ---------------------------------------------------------------------------

const BATTERY_BOOTSTRAP: &str = include_str!("scripts/battery_bootstrap.ps1");

const BATTERY_GET_BODY: &str = include_str!("scripts/battery_get_body.ps1");

const BATTERY_ON_BODY: &str = include_str!("scripts/battery_on_body.ps1");

const BATTERY_OFF_BODY: &str = include_str!("scripts/battery_off_body.ps1");

// ---------------------------------------------------------------------------
// Lenovo Vantage 电源模式（IdeaPowerAgent.dll，普通用户权限）
//
// Windows 侧没有可编程接口，只有 Vantage 的托管 Addin 暴露了
// GetITSMode / SetITSMode（见 docs/08-vantage-power-mode.md）。
// ---------------------------------------------------------------------------

const VANTAGE_POWER_BOOTSTRAP: &str = include_str!("scripts/vantage_power_bootstrap.ps1");

// ---------------------------------------------------------------------------
// 节能模式 = Lenovo Vantage 的「静音省电」+ Windows 11 Energy Saver
//
// 没有公开的即时 API：注册表 EnergySaverState 要重启，WNF 写入被 ACL 挡住
// （SYSTEM 写在 Session 0，跟用户会话隔离）。所以走快速设置 UI 点击：
//   Win+A -> 点击「节能模式」按钮 -> Win+A 关闭
// 坐标是相对屏幕右下角的逻辑像素偏移，按 DPI 缩放；当前 3072x1920 @200%
// 下按钮中心为 (2894, 1298)。如果快速设置的布局/固定项变了，改这两个数。
// 点击后读注册表校验，没变就报错，不会静默成功。
//
// 只用鼠标点击，不用键盘导航（2026-10-25 改）：原先的 `Home` -> `Right` x2 ->
// `Down` -> `Space` 靠的是「焦点落在第几格」，而 Space 切换的是**当前焦点项**。
// 固定的按钮一旦增删（蓝牙 / 飞行模式 / 亮度…），`Down` 就停到别的行，Space
// 直接把蓝牙关掉或打开飞行模式。鼠标点偏只是点空，校验会发现状态没变并报错，
// 最坏结果是「没生效」而不是「切错了别的东西」。
// ---------------------------------------------------------------------------

const ENERGY_SAVER_BOOTSTRAP: &str = include_str!("scripts/energy_saver_bootstrap.ps1");

/// 合并后的状态：Vantage 是「静音省电」**并且** Windows Energy Saver 打开才算开
const ENERGY_SAVER_GET_COMBINED: &str = include_str!("scripts/energy_saver_get_combined.ps1");

/// 切 Vantage 的部分（Energy Saver 那段复用原来的 ON/OFF body）
const ENERGY_SAVER_VANTAGE_ON: &str = include_str!("scripts/energy_saver_vantage_on.ps1");

const ENERGY_SAVER_VANTAGE_OFF: &str = include_str!("scripts/energy_saver_vantage_off.ps1");

const ENERGY_SAVER_ON_BODY: &str = include_str!("scripts/energy_saver_on_body.ps1");

const ENERGY_SAVER_OFF_BODY: &str = include_str!("scripts/energy_saver_off_body.ps1");

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Clash Party 订阅：读 profile.yaml 的当前订阅 + 上次更新时间，回车触发更新
//
// 更新流程：下载订阅 → 覆盖 profiles/<id>.yaml → 改 profile.yaml 的 updated
// → 重启 Clash Party。只有它自己会重新生成 work/config.yaml，
// 单靠内核 API reload 会丢掉端口 / TUN / 规则集等它合并出来的设置。
// ---------------------------------------------------------------------------

const CLASH_INFO_GET: &str = include_str!("scripts/clash_info_get.ps1");

const CLASH_UPDATE: &str = include_str!("scripts/clash_update.ps1");

// 保持唤醒：nosleep（D:\Softwares\nosleep\nosleep.exe）
// ---------------------------------------------------------------------------

const KEEP_AWAKE_GET: &str = include_str!("scripts/keep_awake_get.ps1");

const KEEP_AWAKE_ON: &str = include_str!("scripts/keep_awake_on.ps1");

const KEEP_AWAKE_OFF: &str = include_str!("scripts/keep_awake_off.ps1");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_user_file() {
        let text = r#"
[[items]]
title = "电池养护"
kind = "toggle"
group = "电源"
get = "echo 1"
on = "echo on"
off = "echo off"
on_value = "1"

[[items]]
title = "性能模式"
kind = "choice"
options = ["安静", "均衡", "性能"]
get = "echo 均衡"
set = "perf {value}"
"#;
        let file: ActionsFile = toml::from_str(text).expect("应该能解析");
        assert_eq!(file.items.len(), 2);
        assert_eq!(file.items[0].kind, SpecKind::Toggle);
        assert_eq!(file.items[0].id(), "电池养护");
        assert_eq!(file.items[1].kind, SpecKind::Choice);
        assert_eq!(file.items[1].options.len(), 3);
    }

    #[test]
    fn on_value_has_sensible_defaults() {
        for raw in ["1", "true", "ON", "yes", "开", " enabled "] {
            assert!(parse_on_value(raw, None), "{raw} 应该算开");
        }
        for raw in ["0", "false", "off", "关", ""] {
            assert!(!parse_on_value(raw, None), "{raw} 应该算关");
        }

        // 指定 on_value 之后只看它
        assert!(parse_on_value("dark", Some("dark")));
        assert!(!parse_on_value("1", Some("dark")));
    }

    #[test]
    fn substitutes_value_placeholder() {
        assert_eq!(substitute("perf {value}", "性能"), "perf 性能");
        assert_eq!(substitute("no placeholder", "x"), "no placeholder");
    }

    #[test]
    fn base64_matches_known_vector() {
        // PowerShell 的 -EncodedCommand 编码是 UTF-16LE
        assert_eq!(base64_utf16le("A"), "QQA=");
        assert_eq!(base64_utf16le("AB"), "QQBCAA==");
        assert_eq!(base64_utf16le(""), "");
    }

    #[test]
    fn user_specs_override_builtin_by_id() {        let mut list = vec![
            Spec {
                id: Some("dark-mode".to_string()),
                title: "内置".to_string(),
                ..Spec::default()
            },
            Spec {
                id: Some("other".to_string()),
                title: "别的".to_string(),
                ..Spec::default()
            },
        ];
        merge(
            &mut list,
            vec![Spec {
                id: Some("dark-mode".to_string()),
                title: "用户".to_string(),
                ..Spec::default()
            }],
        );
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].title, "别的");
        assert_eq!(list[1].title, "用户");
    }

    #[test]
    fn action_entries_get_a_longer_timeout() {
        // 「干活」的条目（下载 / 重启应用）固定开销就 3s 起步，5s 必然误报超时
        let action = Spec {
            kind: SpecKind::Action,
            ..Spec::default()
        };
        assert_eq!(action.limit(), ACTION_TIMEOUT);
        // 读状态的开关仍然只能卡 5s：它们每次打开 `:set` 都要跑一遍
        assert_eq!(Spec::default().limit(), TIMEOUT);

        // 用户 `actions.toml` 里写了 timeout 就以它为准
        let custom = Spec {
            timeout: Some(120),
            ..Spec::default()
        };
        assert_eq!(custom.limit(), Duration::from_secs(120));
    }

    #[test]
    fn encoded_commands_are_shortened_in_errors() {
        // 报错里别把整段 base64 刷到状态栏（用户只能看到 `... -NonInteract` 被截掉）
        let command = "powershell -NoProfile -NonInteractive -EncodedCommand QQBCAA==";
        assert_eq!(
            display_command(command),
            "powershell -NoProfile -NonInteractive -EncodedCommand …"
        );
        // 用户自己的 cmd 命令原样显示
        assert_eq!(display_command("echo 1"), "echo 1");
    }

    #[test]
    fn parses_clash_profile_yaml_like_script() {
        let yaml = r#"
current: p2
items:
  - id: p1
    name: 备用节点
    updated: 0
  - id: p2
    name: 云上极速
    updated: 1000000000
"#;
        // 刚刚
        assert_eq!(
            parse_clash_profile_yaml(yaml, 1_000_020_000).as_deref(),
            Some("云上极速 · 刚刚")
        );
        // 3 小时前
        assert_eq!(
            parse_clash_profile_yaml(yaml, 1_000_000_000 + 3 * 3_600_000).as_deref(),
            Some("云上极速 · 3 小时前")
        );
        // 从未更新
        let yaml_zero = yaml.replace("current: p2", "current: p1");
        assert_eq!(
            parse_clash_profile_yaml(&yaml_zero, 2_000_000_000).as_deref(),
            Some("备用节点 · 从未更新")
        );
    }
}
