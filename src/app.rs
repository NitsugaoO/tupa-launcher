//! 应用状态与事件处理

use std::sync::mpsc::{Receiver, Sender};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;

use crate::config::Config;
use crate::exec;
use crate::i18n;
use crate::providers::{
    self, Action, Cmd, Column, Control, DEFAULT_COLUMNS, Evt, Item, Kind, Parsed, ProviderInfo,
    RowLayout, commands,
};
use crate::theme::Theme;
use crate::{clipboard, favorites, history};

/// 命令 / 修饰符的补全候选状态。
///
/// `start..end` 是要被替换的**字符**区间（光标前的那个词里、最后一个 `:` 之后的部分）。
#[derive(Debug, Clone)]
pub struct Completion {
    pub start: usize,
    pub end: usize,
    pub candidates: Vec<String>,
    /// 与 `candidates` 一一对应的说明（状态栏里显示）
    pub descriptions: Vec<String>,
    /// 已经 Tab 到第几个了（`None` = 还没开始循环）
    pub index: Option<usize>,
}

pub struct App {
    /// 输入行内容
    pub input: String,
    /// 光标位置（**字符**下标，不是字节）
    pub cursor: usize,
    /// 选区锚点（字符下标）。`None` = 没有选区。
    ///
    /// 选区范围 = `min(anchor, cursor)..max(anchor, cursor)`，
    /// 所以「活动端」永远是 `cursor`（Shift+← 往后涨就等于往左扩）。
    pub anchor: Option<usize>,
    /// 当前结果
    pub items: Vec<Item>,
    pub list_state: ListState,
    /// 所有 provider 的元信息
    pub infos: Vec<ProviderInfo>,
    /// 默认 provider（输入不带 `:` 前缀时用）
    default_idx: usize,
    /// 命令列表 provider 的下标
    commands_idx: Option<usize>,
    /// 开屏内容 provider（收藏 + 最近命令）的下标
    home_idx: usize,
    /// 当前生效的 provider
    pub active: usize,
    /// 命令前缀的结束位置（字节下标），用于高亮
    pub prefix_end: Option<usize>,
    /// 已激活的命令前缀占 `input` 的前几个**字符**（`@z` → `Some(3)`）。
    ///
    /// 判据就一条：关键字命中**真实 provider**（命令列表 / 默认搜索不算）。
    /// **不要求空格** —— `parse` 本身不要求，列表在 `@z` 就已经切到目录跳转了，
    /// chip 必须同一时刻出现，否则看着错位。带修饰符的 `@z:yazi` 也整体成块。
    /// GUI 把它画成原子 chip（字形 + 关键字）；编辑上也不许光标进入其中。
    pub chip_end: Option<usize>,
    /// 当前结果的列宽规格
    pub columns: &'static [Column],
    /// 这一屏的行宽怎么算（开屏是自然排，其余是对齐表）
    pub layout: RowLayout,
    /// 传给当前 provider 的参数
    args: String,
    /// 关键字上的修饰符（`:app:admin` → `["admin"]`）
    flags: Vec<String>,
    pub theme: Theme,
    /// 状态栏消息：`(文本, 是否错误)`
    pub status: Option<(String, bool)>,
    pub should_quit: bool,
    /// 请求隐藏面板（不是退出）—— 进程继续跑，下次热键瞬时唤起
    pub should_hide: bool,
    /// 是否已经收到过第一批结果（用于避免启动瞬间闪出"列表为空"的提示）
    pub loaded: bool,
    /// 后台查询还没回来（状态栏显示一个省略号）
    pub pending: bool,
    /// 详细信息模式（Ctrl+Tab）：每列纵向铺开
    pub detail: bool,
    /// 选择模式（Shift+Tab）：Tab 循环、1-9 跳转
    pub select_mode: bool,
    /// 补全候选（有候选时在输入行下面多显示一行）
    pub completion: Option<Completion>,
    /// 输入法预编辑文本（只有 `--gui` 会填，TUI 里终端自己画）
    pub preedit: String,
    /// 每帧 +1，给选中行的左右滚动计步
    pub tick: u64,
    /// 是否显示右下角的快捷键提示
    pub show_hints: bool,
    /// 当前画面有没有需要持续重绘的东西（选中行超宽、要左右滚动）
    pub animate: bool,
    /// 开屏（以及 Esc 清空后）的输入内容：命令前缀或空串，由配置决定
    home: String,
    /// `[general] clipboard`：开屏要不要给一条「剪贴板里的路径 / 网址」
    clipboard_on: bool,
    /// `[general] completion`：要不要算命令 / 修饰符补全（默认关，见 `config.rs`）
    completion_on: bool,
    /// 开屏那条剪贴板条目。
    ///
    /// 在 `refresh_with` 里**同步**算好并插到列表前面 —— 不要把这件事留给后台
    /// provider：那样 clip 行要排在整批结果里、等 worker 回来才出现（体感就是
    /// 「呼出后 clip 行迟一步」）。剪贴板读取是微秒级，放 UI 线程不卡。
    clip: Option<Item>,
    /// 命令前缀（`:` / `@` …），修饰符分隔符也用它
    prefix: char,
    /// 请求序号：只接受最新一次请求的结果，丢弃过期结果
    generation: u64,
    /// 收藏的内存快照（渲染时判断星标用）
    favorites: Vec<Item>,
    /// 命令历史，最新的在前（每条带执行的条目快照）
    history: Vec<history::Entry>,
    /// 历史浏览游标；`None` = 正在编辑新输入
    history_cursor: Option<usize>,
    /// 进入历史浏览前正在输入的内容，`Ctrl+↓` 回到它
    draft: String,
    /// 开关 / 选项 / 数值的写操作正在后台跑（防止连按回车重复提交）
    applying: bool,
    /// 刷新后要恢复的选中位置（切换开关后不要跳回第一项）
    pending_selection: Option<usize>,
    cmd_tx: Sender<Cmd>,
    evt_rx: Receiver<Evt>,
}

/// 右键菜单里一项能做什么。
///
/// 只放「对某一行」的操作：菜单本身的开 / 关、位置、绘制都在 GUI 层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// 以管理员身份启动（`Action::Launch` 的 `elevated = true`，会弹 UAC）
    RunAsAdmin,
    /// 在文件资源管理器里定位
    Reveal,
    /// 收藏 / 取消收藏
    ToggleFavorite,
    /// 从 `history.json` 里删掉这一条
    RemoveHistory,
}

impl App {
    pub fn new(cfg: Config, theme: Theme) -> Self {
        let default_keyword = cfg.general.default_provider.clone();

        let providers = providers::build(&cfg);
        let infos = providers::infos(&providers);
        let default_idx = infos
            .iter()
            .position(|i| i.keyword == default_keyword)
            .unwrap_or(0);
        let commands_idx = providers::commands_index(&infos);
        // 开屏内容：输入为空时显示收藏 + 最近命令
        let home_idx = infos
            .iter()
            .position(|info| info.keyword == providers::home::KEYWORD)
            .unwrap_or(default_idx);

        let (cmd_tx, evt_rx) = providers::spawn_worker(providers);

        let prefix = cfg.general.command_prefix.chars().next().unwrap_or(':');

        // 开屏显示命令列表：预填前缀的话就直接在命令模式里
        let home = if cfg.general.prefill_colon {
            prefix.to_string()
        } else {
            String::new()
        };
        let cursor = home.chars().count();

        App {
            input: home.clone(),
            cursor,
            anchor: None,
            items: Vec::new(),
            list_state: ListState::default(),
            infos,
            default_idx,
            commands_idx,
            home_idx,
            active: default_idx,
            prefix_end: None,
            chip_end: None,
            columns: DEFAULT_COLUMNS,
            layout: RowLayout::Aligned,
            args: String::new(),
            flags: Vec::new(),
            theme,
            status: None,
            should_quit: false,
            should_hide: false,
            loaded: false,
            pending: false,
            detail: false,
            select_mode: false,
            completion: None,
            preedit: String::new(),
            tick: 0,
            show_hints: cfg.general.show_hints,
            animate: false,
            home,
            clipboard_on: cfg.general.clipboard && !cfg!(test),
            completion_on: cfg.general.completion,
            clip: None,
            prefix,
            generation: 0,
            // 测试时不要读用户真实的收藏 / 历史，避免互相影响
            favorites: if cfg!(test) {
                Vec::new()
            } else {
                favorites::load()
            },
            history: if cfg!(test) {
                Vec::new()
            } else {
                history::load()
            },
            history_cursor: None,
            draft: String::new(),
            applying: false,
            pending_selection: None,
            cmd_tx,
            evt_rx,
        }
    }

    /// 重新解析输入并把查询丢给后台
    pub fn refresh(&mut self) {
        self.refresh_with(false);
    }

    /// 刷新并尽量留在原来选中的那一项（开关写入完成后用）
    pub fn refresh_keep_selection(&mut self) {
        self.refresh_with(true);
    }

    fn refresh_with(&mut self, keep_selection: bool) {
        let line = self.input.clone();
        let commands_idx = self.commands_idx;
        let default_idx = self.default_idx;

        // 开屏（输入为空）走 home：收藏 + 最近命令；一开始打字就回到正常解析
        // 最后一个字段 `activated` = 关键字真的落到了某个 provider 上
        // （命令列表 / 默认搜索都不算 —— 那两种情况下前缀还只是普通文字）
        let (idx, flags, args, is_command, activated) = if line.is_empty() {
            (self.home_idx, Vec::new(), String::new(), false, false)
        } else {
            match providers::parse(&self.infos, &line, self.prefix) {
                Parsed::Default => (default_idx, Vec::new(), line.clone(), false, false),
                Parsed::Command {
                    provider,
                    flags,
                    args,
                } => (provider, flags, args, true, true),
                Parsed::CommandList { query } => match commands_idx {
                    Some(idx) => (idx, Vec::new(), query, true, false),
                    None => (default_idx, Vec::new(), line.clone(), false, false),
                },
            }
        };

        self.active = idx;
        self.args = args;
        self.flags = flags;
        let prefix_end = if is_command {
            providers::prefix_end(&line, self.prefix)
        } else {
            None
        };
        self.prefix_end = prefix_end;
        // 原子前缀：关键字**一命中 provider 就成块**，不等空格 —— 列表切到该 provider 是
        // 同一时刻发生的（`parse` 就不要求空格），只让 chip 等空格会出现「列表已经换了、
        // 输入框还是纯文字」的错位（2026-11-19 用户反馈）。带修饰符的 `@z:yazi` 同理。
        // 代价：被打错时（`@zx`）chip 消失回普通文字，只能整块删重打 —— 原子语义本意。
        self.chip_end = if activated {
            prefix_end.map(|end| line[..end].chars().count())
        } else {
            None
        };
        // 开屏的剪贴板条目：同步算（微秒级），并立即插到列表前面。
        // 后台 provider 也会把它算进去， `drain_events` 里会去重。
        self.clip = if line.is_empty() && self.clipboard_on {
            crate::clipboard::text()
                .as_deref()
                .and_then(providers::home::clipboard_item)
        } else {
            None
        };
        self.merge_clip();
        self.pending_selection = if keep_selection {
            self.list_state.selected()
        } else {
            None
        };
        self.queue_query();
        self.update_completion();
    }

    /// 把开屏的剪贴板条目合进当前列表（已在列表里就不重复插）。
    ///
    /// 两个时机都要调：`refresh_with`（输入变化时立即上屏）、
    /// `drain_events`（后台结果整批覆盖列表之后）。
    fn merge_clip(&mut self) {
        let Some(item) = self.clip.clone() else {
            return;
        };
        if self.items.iter().any(|existing| existing.action == item.action) {
            return;
        }
        self.items.insert(0, item);
    }

    fn queue_query(&mut self) {
        self.generation += 1;
        let _ = self.cmd_tx.send(Cmd::Query {
            generation: self.generation,
            provider: self.active,
            args: self.args.clone(),
            flags: self.flags.clone(),
        });
        self.status = None;
        self.pending = true;
    }

    /// 收取后台结果（非阻塞），返回本次是否处理了有效事件
    pub fn drain_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok(evt) = self.evt_rx.try_recv() {
            match evt {
                Evt::Results {
                    generation,
                    items,
                    columns,
                    layout,
                    keep_selection,
                } => {
                    if generation != self.generation {
                        continue; // 过期结果
                    }
                    changed = true;
                    let prev_selected = self.list_state.selected();
                    self.items = items;
                    self.columns = columns;
                    self.layout = layout;
                    self.loaded = true;
                    self.pending = false;
                    // 后台结果里没有 clip 那一行时，把同步算好的那条补回最前面
                    self.merge_clip();

                    // 切换开关后刷新 / 渐进回填时留在原位置，不要跳回第一条
                    let keep = self
                        .pending_selection
                        .take()
                        .or_else(|| keep_selection.then_some(prev_selected).flatten());
                    self.list_state = ListState::default();
                    if !self.items.is_empty() {
                        let index = keep
                            .filter(|index| *index < self.items.len())
                            .unwrap_or_else(|| default_selection(&self.items));
                        self.list_state.select(Some(index));
                    }
                }
                Evt::Applied { generation, result } => {
                    // 无论结果是否过期都要复位，否则以后按回车就再也发不出请求了
                    self.applying = false;
                    if generation != self.generation {
                        continue; // 等待期间输入变了，状态栏就不再提示
                    }
                    changed = true;
                    let (message, is_error) = match result {
                        Ok(message) => (message, false),
                        Err(error) => (error, true),
                    };
                    // 重新读一遍状态（queue_query 会清空 status，所以之后再写回）
                    self.refresh_keep_selection();
                    self.status = Some((message, is_error));
                }
            }
        }
        changed
    }

    pub fn active_description(&self) -> &str {
        self.infos
            .get(self.active)
            .map(|i| i.description.as_str())
            .unwrap_or("")
    }

    /// 当前生效的 provider 关键字
    fn active_keyword(&self) -> &str {
        self.infos
            .get(self.active)
            .map(|i| i.keyword.as_str())
            .unwrap_or("")
    }

    /// 这一条是否已收藏（渲染星标用）
    pub fn is_favorite(&self, item: &Item) -> bool {
        favorites::contains(&self.favorites, item)
    }

    /// 正在 Tab 循环补全时，当前候选的说明（状态栏显示）
    pub fn completion_description(&self) -> Option<String> {
        let completion = self.completion.as_ref()?;
        let index = completion.index?;
        let candidate = completion.candidates.get(index)?;
        let description = completion.descriptions.get(index)?;
        if description.is_empty() {
            return None;
        }
        Some(i18n::completion_description(candidate, description))
    }

    /// 结果为空时给出的提示
    pub fn empty_hint(&self) -> String {
        match self.infos.get(self.active) {
            Some(info) => match info.keyword.as_str() {
                ":" => i18n::hint_commands().to_string(),
                "ev" => i18n::hint_ev().to_string(),
                "app" => i18n::hint_app().to_string(),
                "set" => i18n::hint_switch().to_string(),
                _ => info.description.clone(),
            },
            None => String::new(),
        }
    }

    /// 状态栏右下角的提示（选中控件时换一套按键说明）
    pub fn shortcut_hint(&self) -> &'static str {
        let is_control = self
            .list_state
            .selected()
            .and_then(|index| self.items.get(index))
            .is_some_and(|item| item.control.is_control());
        if is_control {
            i18n::shortcut_hint_control()
        } else {
            i18n::shortcut_hint()
        }
    }

    // -----------------------------------------------------------------
    // 键位
    // -----------------------------------------------------------------

    pub fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);

        // 选择模式只认这几个键，其他键（输入、翻历史……）都退回普通模式
        if self.select_mode && !is_select_mode_key(key.code) {
            self.select_mode = false;
        }

        match key.code {
            KeyCode::Esc => {
                if self.select_mode {
                    self.select_mode = false;
                } else if self.at_home() {
                    // 已经在开屏状态：隐藏面板
                    self.should_hide = true;
                } else {
                    // 清空输入，回到开屏（命令列表）
                    self.set_home();
                }
            }
            KeyCode::Char('q') if ctrl => self.should_quit = true,
            // Ctrl+C 现在是「复制」（Windows 习惯）；退出改用 Ctrl+Q。
            // 以前 Ctrl+C 直接 `should_quit`，选区和剪贴板都无从谈起。
            KeyCode::Char('a') if ctrl => self.select_all(),
            KeyCode::Char('c') if ctrl => self.copy(false),
            KeyCode::Char('x') if ctrl => self.copy(true),
            KeyCode::Char('v') if ctrl => self.paste(),
            KeyCode::Char('d') if ctrl => self.toggle_favorite(),
            KeyCode::Char('w') if ctrl => self.delete_word(),
            KeyCode::Char('o') if ctrl => self.toggle_detail(),
            KeyCode::Char('e') if ctrl => self.reveal_selected(),
            KeyCode::Char('p') if ctrl => self.move_selection(-1),
            KeyCode::Char('n') if ctrl => self.move_selection(1),
            KeyCode::Char(c @ '1'..='9') if self.select_mode => {
                self.move_selection(c as isize - '0' as isize);
            }
            KeyCode::Char(c) if !ctrl && !alt => self.insert_char(c),
            KeyCode::Backspace if ctrl => self.delete_word(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left => {
                // 开关 / 选项 / 数值：←→ 调值，不移动输入光标
                if !ctrl && !alt && self.adjust_control(-1) {
                    return;
                }
                // Ctrl+← 跳词（路径里的 `\` `.` `:` 也算分隔，能逐段跳）
                let to = if ctrl {
                    self.word_boundary(self.cursor, false)
                } else {
                    self.cursor.saturating_sub(1)
                };
                self.move_cursor(to, shift);
            }
            KeyCode::Right => {
                if !ctrl && !alt && self.adjust_control(1) {
                    return;
                }
                let to = if ctrl {
                    self.word_boundary(self.cursor, true)
                } else if self.cursor < self.char_len() {
                    self.cursor + 1
                } else {
                    self.cursor
                };
                self.move_cursor(to, shift);
            }
            KeyCode::Home => self.move_cursor(0, shift),
            KeyCode::End => self.move_cursor(self.char_len(), shift),
            // 历史翻页不再占用 Ctrl+↑/↓：输入模式下 ↑ 直接翻（GUI 决定，见 `handle_key`），
            // 列表模式下 ↑↓ 仍是移动选择
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            // Ctrl+Tab 在部分终端里会被识别成 BackTab + Ctrl
            KeyCode::BackTab if ctrl => self.toggle_detail(),
            KeyCode::Tab if ctrl => self.toggle_detail(),
            // Shift+Tab：进入 / 退出选择模式
            KeyCode::BackTab => self.toggle_select_mode(),
            KeyCode::Tab => {
                if self.select_mode {
                    self.move_selection(1);
                } else {
                    self.complete();
                }
            }
            KeyCode::Enter => {
                if ctrl || alt {
                    self.reveal_selected();
                } else {
                    self.select_mode = false;
                    // 控件行：回车应用新值，不隐藏面板
                    if !self.activate_control() {
                        self.execute();
                    }
                }
            }
            _ => {}
        }
    }

    fn execute(&mut self) {
        let Some(item) = self.selected_item() else {
            return;
        };

        // 命令列表里的条目：只是把输入补成 `:命令 `
        if let Action::FillInput(text) = &item.action {
            let text = text.clone();
            self.set_input(text);
            return;
        }

        // 控件行不应该走到这里（回车会先走 activate_control），防御一下
        if item.control.is_control() {
            self.activate_control();
            return;
        }

        match exec::run(&item.action) {
            Ok(_) => self.finish_open(item),
            Err(e) => self.status = Some((format!("{e:#}"), true)),
        }
    }

    /// 执行（或定位）成功后的统一收尾：记历史 + 隐藏面板。
    ///
    /// 回车和 `Ctrl+E` 共用 —— 两个键只在「做什么」上不同，收尾不该有差别：
    /// 少了隐藏，提示会一直挂在面板里；少了记账，这一次就永远进不了历史。
    fn finish_open(&mut self, item: Item) {
        if self.at_home() {
            // 开屏（输入框空着）没有输入行可当历史键，按条目本身累加次数
            self.bump_item(&item);
        } else {
            self.remember_input(Some(item));
        }
        // 成功就隐藏面板，把屏幕让给刚打开的程序（进程留着，下次唤起更快）
        self.should_hide = true;
    }

    /// 回车 / 空格：把控件的新值写出去（不隐藏面板）。
    ///
    /// 返回 `false` 表示当前选中的不是控件，调用方继续走普通执行。
    fn activate_control(&mut self) -> bool {
        let Some(index) = self.list_state.selected() else {
            return false;
        };
        let Some(item) = self.items.get(index).cloned() else {
            return false;
        };
        if !item.control.is_control() {
            return false;
        }

        let Action::SetControl { id, .. } = &item.action else {
            return false;
        };

        // 上一次写操作还没回来：忽略这次回车，避免重复执行
        if self.applying {
            return true;
        }

        let value = match &item.control {
            Control::Toggle { value } => {
                if *value {
                    "off".to_string()
                } else {
                    "on".to_string()
                }
            }
            Control::Choice { options, index } => match options.get(*index) {
                Some(option) => option.clone(),
                None => return true,
            },
            Control::Number { value, .. } => value.to_string(),
            Control::Action { .. } => String::new(),
            Control::Loading => {
                self.status = Some((i18n::control_loading_hint().to_string(), false));
                return true;
            }
            Control::Unavailable => {
                self.status = Some((i18n::control_unavailable_hint().to_string(), true));
                return true;
            }
            Control::Run => return false,
        };

        let id = id.clone();
        self.applying = true;
        self.status = Some((i18n::control_applying(item.title()), false));
        let _ = self.cmd_tx.send(Cmd::Apply {
            generation: self.generation,
            action: Action::SetControl { id, value },
        });
        true
    }

    /// ←→：只改本地显示值，回车才真正写出去
    fn adjust_control(&mut self, delta: isize) -> bool {
        let Some(index) = self.list_state.selected() else {
            return false;
        };
        let Some(item) = self.items.get_mut(index) else {
            return false;
        };
        if !item.control.adjust(delta) {
            return false;
        }
        let title = item.title().to_string();
        let label = item.control.label();
        self.status = Some((i18n::control_value(&title, &label), false));
        true
    }

    /// 收藏 / 取消收藏当前选中项
    fn toggle_favorite(&mut self) {
        let Some(item) = self.selected_item() else {
            return;
        };
        if matches!(item.action, Action::FillInput(_)) {
            self.status = Some((i18n::cannot_favorite_command().to_string(), false));
            return;
        }

        let result = favorites::toggle(&item);

        // 内存快照跟磁盘保持一致
        self.favorites = favorites::load();

        // 正在看 fav 列表时，删掉一条要刷新列表
        if self.active_keyword() == "fav" {
            self.queue_query();
        }

        self.status = Some(match result {
            Ok(true) => (i18n::favorited(item.title()), false),
            Ok(false) => (i18n::unfavorited(item.title()), false),
            Err(e) => (format!("{e:#}"), true),
        });
    }

    /// 详细信息模式：每列纵向铺开
    fn toggle_detail(&mut self) {
        self.detail = !self.detail;
        self.status = Some((
            if self.detail {
                i18n::detail_mode_on().to_string()
            } else {
                i18n::detail_mode_off().to_string()
            },
            false,
        ));
    }

    /// 选择模式：不用上下键也能移动指针
    fn toggle_select_mode(&mut self) {
        self.select_mode = !self.select_mode;
        if self.select_mode {
            self.status = Some((i18n::select_mode().to_string(), false));
        } else {
            self.status = None;
        }
    }

    // -----------------------------------------------------------------
    // 命令补全
    // -----------------------------------------------------------------

    fn update_completion(&mut self) {
        // 关掉补全（默认）就一次都不算：候选浮层、状态栏说明、Tab 循环全都没有
        self.completion = if self.completion_on {
            self.compute_completion()
        } else {
            None
        };
    }

    /// 光标前那个词里，若最后一个 `:` 后面还在输入，就给出候选：
    ///
    /// - `:ap` → 补全命令名
    /// - `:web:we` → 补全修饰符
    /// - 已经有空格（进入参数区）→ 不补全
    fn compute_completion(&self) -> Option<Completion> {
        let chars: Vec<char> = self.input.chars().collect();
        if self.cursor == 0 || self.cursor > chars.len() {
            return None;
        }

        let mut start = self.cursor;
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let token: String = chars[start..self.cursor].iter().collect();

        // 分隔符既可以是命令前缀，也可以是 `:`（和 providers::parse 保持一致）
        let colon = token.rfind([self.prefix, ':'])?;
        let separator = token[colon..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        let typed = &token[colon + separator..];
        let typed_before = token[..colon].chars().count();
        let is_command = token[..colon].is_empty();

        let (candidates, descriptions) = if is_command {
            let candidates = providers::match_prefix(
                self.infos
                    .iter()
                    .map(|info| info.keyword.as_str())
                    .filter(|keyword| *keyword != commands::KEYWORD),
                typed,
            );
            let descriptions = candidates
                .iter()
                .map(|candidate| {
                    self.infos
                        .iter()
                        .find(|info| &info.keyword == candidate)
                        .map(|info| info.description.clone())
                        .unwrap_or_default()
                })
                .collect();
            (candidates, descriptions)
        } else {
            // 修饰符补全按 provider 来：`:web:` 只该出现 url/week/month/all，
            // 不该把 `:app:` 的 admin 也列出来
            // 只取**第一个**分隔符之前的关键字：`:web:month:` → `web`，
            // 否则 `head` 会变成 `pi:month`，匹配不到 provider 就退化成 KNOWN_FLAGS，
            // 把别的命令的修饰符全列出来。
            let head: String = token[..colon]
                .chars()
                .skip_while(|c| *c == self.prefix)
                .take_while(|c| *c != ':' && *c != self.prefix)
                .collect();
            let allowed = self
                .infos
                .iter()
                .find(|info| info.matches(&head))
                .map(|info| info.flags)
                .unwrap_or(providers::KNOWN_FLAGS);
            // 已经写过的修饰符不再推荐（`:web:month:` 不该再推 month 自己）
            let used: Vec<String> = token[..colon]
                .split([':', self.prefix])
                .filter(|part| !part.is_empty())
                .map(str::to_string)
                .collect();
            let candidates: Vec<String> = providers::match_prefix(allowed.iter().copied(), typed)
                .into_iter()
                .filter(|candidate| !used.iter().any(|used| used.eq_ignore_ascii_case(candidate)))
                .collect();
            let descriptions = candidates
                .iter()
                .map(|candidate| i18n::flag_description(candidate).to_string())
                .collect();
            (candidates, descriptions)
        };

        if candidates.is_empty() {
            return None;
        }

        Some(Completion {
            start: start + typed_before + 1,
            end: self.cursor,
            candidates,
            descriptions,
            index: None,
        })
    }

    /// Tab：在候选里循环，替换光标前那段文字
    fn complete(&mut self) {
        let Some(state) = self.completion.clone() else {
            return;
        };
        if state.candidates.is_empty() {
            return;
        }
        let next = match state.index {
            None => 0,
            Some(i) => (i + 1) % state.candidates.len(),
        };
        self.complete_to(next);
    }

    /// 应用第 `index` 个候选项（Tab 循环、浮层里点选 / 回车都走这里）
    pub fn complete_to(&mut self, index: usize) {
        let Some(state) = self.completion.clone() else {
            return;
        };
        let Some(candidate) = state.candidates.get(index).cloned() else {
            return;
        };
        self.replace_chars(state.start, state.end, &candidate);

        let end = state.start + candidate.chars().count();
        self.refresh();
        // refresh 会重算候选（游标清空），这里把循环游标贴回去
        self.completion = Some(Completion {
            start: state.start,
            end,
            candidates: state.candidates,
            descriptions: state.descriptions,
            index: Some(index),
        });
    }

    /// 只移动候选高亮、**不改输入**（GUI 补全浮层里的 ↑↓）。
    ///
    /// 和 [`Self::complete_to`] 分开：IDE 习惯是箭头看候选、回车才落字。
    pub fn cycle_completion(&mut self, delta: isize) {
        let Some(mut state) = self.completion.clone() else {
            return;
        };
        if state.candidates.is_empty() {
            return;
        }
        let len = state.candidates.len() as isize;
        let current = state.index.unwrap_or(0) as isize;
        state.index = Some((current + delta).rem_euclid(len) as usize);
        self.completion = Some(state);
    }

    // -----------------------------------------------------------------
    // 命令历史
    // -----------------------------------------------------------------

    /// 动作执行成功后把当前输入（以及被执行的条目）记进历史。
    /// 失败的不记，免得污染历史。
    fn remember_input(&mut self, item: Option<Item>) {
        let typed = self.input.trim().to_string();
        self.history_cursor = None;
        self.draft.clear();
        if typed.is_empty() {
            return;
        }
        let line = history_line(&typed, &self.args, item.as_ref(), self.prefix, &self.flags);
        history::push(&mut self.history, &line, item);
        self.save_history();
    }

    /// 把历史落盘。单测里不写 —— 真实文件在配置目录，别让测试覆盖用户的历史。
    fn save_history(&self) {
        #[cfg(not(test))]
        if let Err(e) = history::save(&self.history) {
            eprintln!("保存历史失败：{e:#}");
        }
    }

    /// 在开屏里执行成功：给对应的历史记录 +1 次（让 frecency 也认开屏这条路）。
    ///
    /// 历史里没有这个条目（只在收藏里）就补一条 —— 不然收藏里的东西永远
    /// 进不了 frecency，开屏里也不会因为常用而浮上来。
    fn bump_item(&mut self, item: &Item) {
        if !history::record_open(&mut self.history, item, self.prefix) {
            return;
        }
        self.save_history();
    }

    /// Ctrl+↑：上一条（更早的）输入
    /// ↑：翻出上一条历史（GUI 输入模式直接调，TUI 也能用）
    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_cursor {
            None => {
                // 第一次进入历史浏览：先记住正在输入的内容
                self.draft = self.input.clone();
                0
            }
            Some(i) => (i + 1).min(self.history.len() - 1),
        };
        self.history_cursor = Some(next);
        let line = self.history[next].line.clone();
        self.set_input(line);
    }

    /// Ctrl+↓：下一条（更新的）输入，到底就回到原来的草稿
    /// ↓：往更新的方向翻；翻到底回草稿并退出历史模式
    pub fn history_next(&mut self) {
        match self.history_cursor {
            None => {}
            Some(0) => {
                self.history_cursor = None;
                let draft = std::mem::take(&mut self.draft);
                self.set_input(draft);
            }
            Some(i) => {
                self.history_cursor = Some(i - 1);
                let line = self.history[i - 1].line.clone();
                self.set_input(line);
            }
        }
    }

    /// 任何手动编辑都退出历史浏览模式
    /// 退出历史浏览（Esc / 任何编辑操作）
    pub fn leave_history(&mut self) {
        self.history_cursor = None;
        self.draft.clear();
    }

    /// 现在是不是停在开屏状态
    fn at_home(&self) -> bool {
        self.input == self.home
    }

    /// 回到开屏状态（`:` 或空串，取决于配置）
    fn set_home(&mut self) {
        self.input = self.home.clone();
        self.cursor = self.input.chars().count();
        self.anchor = None;
        self.leave_history();
        self.refresh();
    }

    /// 整体替换输入并把光标放到末尾
    fn set_input(&mut self, line: String) {
        self.input = line;
        self.cursor = self.input.chars().count();
        self.anchor = None;
        self.refresh();
    }

    fn reveal_selected(&mut self) {
        let Some(item) = self.selected_item() else {
            return;
        };

        // 哪些动作有可定位路径，由 Action 自己说（见 Action::reveal_target）
        let target = match item.action.reveal_target() {
            Ok(path) => path,
            Err(message) => {
                self.status = Some((message, true));
                return;
            }
        };

        match exec::run(&Action::Reveal(target)) {
            // 定位成功后和回车一样收尾：焦点已经交给资源管理器了，面板留着只是挡屏幕
            Ok(_) => self.finish_open(item),
            Err(e) => self.status = Some((format!("{e:#}"), true)),
        }
    }

    fn selected_item(&self) -> Option<Item> {
        let idx = self.list_state.selected()?;
        self.items.get(idx).cloned()
    }

    // -----------------------------------------------------------------
    // 右键菜单
    // -----------------------------------------------------------------

    /// 这一行能给的菜单项（顺序即显示顺序）。空向量 = 不弹菜单。
    ///
    /// 只给真正做得到的项：能不能定位问 `Action::reveal_target`，能不能提权问
    /// `Action::Launch { elevated }`，能不能删看 `history` 里有没有这条。
    pub fn menu_for(&self, index: usize) -> Vec<(String, MenuAction)> {
        let Some(item) = self.items.get(index) else {
            return Vec::new();
        };
        let mut menu = Vec::new();

        // 管理员运行：只有普通启动有这个概念（已经是提权态的不重复给）
        if matches!(&item.action, Action::Launch { elevated: false, .. }) {
            menu.push((
                i18n::menu_run_as_admin().to_string(),
                MenuAction::RunAsAdmin,
            ));
        }
        if item.action.reveal_target().is_ok() {
            menu.push((i18n::menu_reveal().to_string(), MenuAction::Reveal));
        }
        // 命令列表（FillInput）没有可收藏的目标
        if !matches!(item.action, Action::FillInput(_)) {
            let label = if favorites::contains(&self.favorites, item) {
                i18n::menu_unfavorite()
            } else {
                i18n::menu_favorite()
            };
            menu.push((label.to_string(), MenuAction::ToggleFavorite));
        }
        if self.history_has(item) {
            menu.push((
                i18n::menu_remove_history().to_string(),
                MenuAction::RemoveHistory,
            ));
        }
        menu
    }

    /// 历史里是否有这个条目（删菜单项只对真在 `history.json` 里的行显示）。
    ///
    /// 只比 `item.action`：老记录只有输入行（`item: None`），那些行是 `FillInput`，
    /// 对不上任何具体目标，也就不给「删除」选项。
    fn history_has(&self, item: &Item) -> bool {
        self.history
            .iter()
            .any(|entry| entry.item.as_ref().is_some_and(|snapshot| snapshot.action == item.action))
    }

    /// 执行右键菜单项。返回 `true` = 调用方要隐藏面板。
    pub fn run_menu(&mut self, index: usize, action: MenuAction) -> bool {
        if index >= self.items.len() {
            return false;
        }
        // 菜单操作全作用于「刚右键的那一行」：先选中它，后面复用的方法就看这个
        self.list_state.select(Some(index));

        match action {
            MenuAction::RunAsAdmin => {
                let Some(item) = self.items.get(index).cloned() else {
                    return false;
                };
                let Action::Launch { command, args, .. } = item.action.clone() else {
                    return false;
                };
                let elevated = Action::Launch {
                    command,
                    args,
                    elevated: true,
                };
                match exec::run(&elevated) {
                    Ok(_) => {
                        self.finish_open(item);
                        self.should_hide
                    }
                    Err(e) => {
                        self.status = Some((format!("{e:#}"), true));
                        false
                    }
                }
            }
            MenuAction::Reveal => {
                self.reveal_selected();
                self.should_hide
            }
            MenuAction::ToggleFavorite => {
                self.toggle_favorite();
                false
            }
            MenuAction::RemoveHistory => {
                let Some(item) = self.items.get(index).cloned() else {
                    return false;
                };
                let before = self.history.len();
                self.history.retain(|entry| {
                    !entry
                        .item
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.action == item.action)
                });
                if self.history.len() == before {
                    return false;
                }
                self.save_history();
                // 列表里那条也得消失（开屏 / `@hist` 都是直接从 history 读的）
                self.refresh_keep_selection();
                self.status = Some((i18n::menu_removed_history(item.title()), false));
                false
            }
        }
    }

    /// 隐藏前把状态清干净，下次唤起时是初始界面
    pub fn reset(&mut self) {
        self.items.clear();
        self.preedit.clear();
        self.list_state = ListState::default();
        self.status = None;
        self.loaded = false;
        self.pending = false;
        self.select_mode = false;
        self.applying = false;
        self.pending_selection = None;
        self.set_home();
    }

    /// 当前是不是在翻输入历史（GUI 用它决定 Esc 先退历史还是清输入）
    pub fn in_history(&self) -> bool {
        self.history_cursor.is_some()
    }

    /// 列表模式 `Home`：选中第一条
    pub fn select_first(&mut self) {
        if !self.items.is_empty() {
            self.list_state.select(Some(0));
        }
    }

    /// 列表模式 `End`：选中最后一条
    pub fn select_last(&mut self) {
        if !self.items.is_empty() {
            self.list_state.select(Some(self.items.len() - 1));
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let len = self.items.len() as isize;
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(len);
        self.list_state.select(Some(next as usize));
    }

    // -----------------------------------------------------------------
    // 输入编辑
    // -----------------------------------------------------------------

    fn char_len(&self) -> usize {
        self.input.chars().count()
    }

    /// 当前选区（字符下标 `start..end`）。`None` = 没有选区
    pub fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        (anchor != self.cursor).then(|| (anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    /// 选中的文本（给复制 / 切切用）
    pub fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection()?;
        Some(self.input.chars().skip(start).take(end - start).collect())
    }

    /// Ctrl+A
    fn select_all(&mut self) {
        if self.input.is_empty() {
            return;
        }
        self.anchor = Some(0);
        self.cursor = self.char_len();
        self.update_completion();
    }

    /// chip 覆盖的文本（不含尾随空格），`None` = 还没成块
    pub fn chip_text(&self) -> Option<String> {
        let end = self.chip_end?;
        Some(self.input.chars().take(end).collect())
    }

    /// 当前 chip 对应的 provider 关键字（GUI 用它选字形）
    pub fn chip_keyword(&self) -> Option<&str> {
        self.chip_end?;
        self.infos.get(self.active).map(|info| info.keyword.as_str())
    }

    /// 移动光标。`extend` = Shift 按下：不动锚点、只改活动端（延伸选区）
    fn move_cursor(&mut self, to: usize, extend: bool) {
        if extend {
            // 第一次按 Shift+← 时把当前位置记为锚点，之后不再变
            if self.anchor.is_none() {
                self.anchor = Some(self.cursor);
            }
        } else {
            self.anchor = None;
        }
        self.cursor = to.min(self.char_len());
        self.update_completion();
    }

    /// 词边界（Ctrl+←/→、Ctrl+Backspace 共用）。
    ///
    /// 分三类：空白 / 字母数字或下划线 / 其它符号。路径里的 `\` `/` `.` `:` `-`
    /// 都归第三类，所以 `C:\Users\Agustin` 能逐段跳，而不是当一整块。
    /// 中文 `is_alphanumeric()` 为真，所以一整串中文算一个词。
    fn word_boundary(&self, from: usize, forward: bool) -> usize {
        let chars: Vec<char> = self.input.chars().collect();
        let len = chars.len();
        let class = |c: char| -> u8 {
            if c.is_whitespace() {
                0
            } else if c.is_alphanumeric() || c == '_' {
                1
            } else {
                2
            }
        };

        let mut i = from.min(len);
        if forward {
            // 先跳过紧跟着的空白，再跳到同类字符结尾
            while i < len && class(chars[i]) == 0 {
                i += 1;
            }
            if i < len {
                let kind = class(chars[i]);
                while i < len && class(chars[i]) == kind {
                    i += 1;
                }
            }
            i
        } else {
            while i > 0 && class(chars[i - 1]) == 0 {
                i -= 1;
            }
            if i > 0 {
                let kind = class(chars[i - 1]);
                while i > 0 && class(chars[i - 1]) == kind {
                    i -= 1;
                }
            }
            i
        }
    }

    /// 删掉选区，光标落在原选区起点。返回「有没有删掉东西」
    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            self.anchor = None;
            return false;
        };
        let from = self.byte_index(start);
        let to = self.byte_index(end);
        self.input.replace_range(from..to, "");
        self.cursor = start;
        self.anchor = None;
        self.leave_history();
        true
    }

    /// Ctrl+C / Ctrl+X。没选区时整行当作选区（启动器里几乎总是想要整行）。
    fn copy(&mut self, cut: bool) {
        let text = self.selected_text().unwrap_or_else(|| self.input.clone());
        if text.is_empty() {
            self.status = Some((i18n::nothing_to_copy().to_string(), true));
            return;
        }
        if !clipboard::set_text(&text) {
            self.status = Some((i18n::clipboard_failed().to_string(), true));
            return;
        }
        if cut && self.delete_selection() {
            self.refresh();
        }
    }

    /// Ctrl+V：粘到光标处（有选区就替换掉）。多行内容压成一行。
    fn paste(&mut self) {
        let Some(text) = clipboard::text() else {
            self.status = Some((i18n::clipboard_empty().to_string(), true));
            return;
        };
        if text.is_empty() {
            return;
        }
        let single_line: String = text
            .chars()
            .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
            .collect();
        let (start, end) = self
            .selection()
            .unwrap_or((self.cursor, self.cursor));
        self.anchor = None;
        self.replace_chars(start, end, &single_line);
        self.refresh();
    }

    /// 字符下标 → 字节下标（中文参数也能安全编辑）
    fn byte_index(&self, char_idx: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_idx)
            .map(|(i, _)| i)
            .unwrap_or(self.input.len())
    }

    /// 替换 `[start, end)` 这段字符，光标放到替换内容之后
    fn replace_chars(&mut self, start: usize, end: usize, text: &str) {
        let from = self.byte_index(start);
        let to = self.byte_index(end);
        self.input.replace_range(from..to, text);
        self.cursor = start + text.chars().count();
        self.anchor = None;
        self.leave_history();
    }

    fn insert_char(&mut self, c: char) {
        // 有选区就先删（和所有编辑器一致：打字/粘贴覆盖选区）
        self.delete_selection();
        let at = self.byte_index(self.cursor);
        self.input.insert(at, c);
        self.cursor += 1;
        self.leave_history();
        self.refresh();
    }

    fn backspace(&mut self) {
        if self.delete_selection() {
            self.refresh();
            return;
        }
        if self.cursor == 0 {
            return;
        }
        let from = self.byte_index(self.cursor - 1);
        let to = self.byte_index(self.cursor);
        self.input.replace_range(from..to, "");
        self.cursor -= 1;
        self.leave_history();
        self.refresh();
    }

    fn delete_forward(&mut self) {
        if self.delete_selection() {
            self.refresh();
            return;
        }
        if self.cursor >= self.char_len() {
            return;
        }
        let from = self.byte_index(self.cursor);
        let to = self.byte_index(self.cursor + 1);
        self.input.replace_range(from..to, "");
        self.leave_history();
        self.refresh();
    }

    /// Ctrl+W / Ctrl+Backspace：删掉光标前的一个词（词边界和 Ctrl+← 一致）
    fn delete_word(&mut self) {
        if self.delete_selection() {
            self.refresh();
            return;
        }
        let i = self.word_boundary(self.cursor, false);
        if i == self.cursor {
            return;
        }
        let from = self.byte_index(i);
        let to = self.byte_index(self.cursor);
        self.input.replace_range(from..to, "");
        self.cursor = i;
        self.leave_history();
        self.refresh();
    }
}

/// 执行成功后写进历史的那一行。
///
/// 正常输入直接用它自己（`@z D:\Archive` 就是 `@z D:\Archive`）。
/// **空参数执行**（`@z` 读剪贴板、`@web` 空输入…）时输入行
/// 只有关键字，拿它当去重键会把每一次执行压成同一条记录、快照互相覆盖，
/// `Ctrl+↑` 回放还会重新读“当前”剪贴板而不是当时那个目录。
/// 这时改用条目自己的标识（完整路径 / 网址 / 命令行），每次执行都独立。
fn history_line(
    typed: &str,
    args: &str,
    item: Option<&Item>,
    prefix: char,
    flags: &[String],
) -> String {
    if args.trim().is_empty()
        && let Some(line) = item.and_then(|item| history::line_for(item, prefix, flags))
    {
        return line;
    }
    typed.to_string()
}

/// 刚拿到结果时的默认选中项。
///
/// 开屏第一行可能是「剪贴板」条目（剪贴板里恰好是个路径 / 网址），
/// 那是顺手可用，但**不该抢默认选中** —— 否则唤出面板后随手一个回车
/// 就会跳到很久以前复制的路径。所以从第二条开始选。
fn default_selection(items: &[Item]) -> usize {
    if items.len() > 1 && items[0].kind == Kind::Clip {
        1
    } else {
        0
    }
}

/// 选择模式里保持模式不放的键
fn is_select_mode_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Esc
            | KeyCode::Enter
            | KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Up
            | KeyCode::Down
            | KeyCode::Char('1'..='9')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 测试用的 App：不动真实配置文件（历史在内存里替换掉）
    fn app() -> App {
        // 补全在配置里默认关（`[general] completion = false`），但它的单测还要测
        let mut cfg = Config::default();
        cfg.general.completion = true;
        let mut app = App::new(cfg, Theme::default());
        app.history = vec![
            history::Entry {
                line: "app code".to_string(),
                item: None,
                hits: 1,
                last_used: 0,
            },
            history::Entry {
                line: "报告".to_string(),
                item: None,
                hits: 1,
                last_used: 0,
            },
        ];
        app
    }

    /// 隐藏面板时要清掉这次会话的输入（GUI 的 `Panel::hide` 与 TUI 主循环都调它）。
    /// 漏掉这一步的表现：执行完应用再唤起，输入框里还是上次那行字。
    #[test]
    fn reset_clears_input_and_cursor() {
        let mut app = app();
        app.set_input("@z abc".to_string());
        app.cursor = 2;
        app.anchor = Some(1);
        assert_eq!(app.input, "@z abc");

        app.reset();

        assert_eq!(app.input, app.home, "输入要回到开屏（默认空串）");
        assert_eq!(app.cursor, app.input.chars().count(), "光标跟着落到末尾");
        assert_eq!(app.anchor, None, "选区要清掉");
        assert!(app.items.is_empty(), "列表清空后再由 refresh 重新填");
    }

    /// 右键菜单：能做什么按条目类型来，做得到才算进去。
    #[test]
    fn menu_offers_only_可行的项() {
        let mut app = app();
        app.items = vec![
            // 普通启动：能提权、能收藏（exe 解析不到就不给「打开位置」）
            Item::new(
                Kind::App,
                vec!["App".to_string()],
                Action::Launch {
                    command: "definitely-not-a-real-exe-xyz".to_string(),
                    args: Vec::new(),
                    elevated: false,
                },
            ),
            // 路径：能定位、能收藏，不能提权
            Item::new(
                Kind::Dir,
                vec!["tmp".to_string()],
                Action::Open(PathBuf::from(r"C:\tmp")),
            ),
            // 命令列表：没有可执行目标，全不给
            Item::new(
                Kind::Help,
                vec!["app".to_string()],
                Action::FillInput("app ".to_string()),
            ),
        ];

        let launch = app.menu_for(0);
        assert!(launch.iter().any(|(_, a)| *a == MenuAction::RunAsAdmin));
        assert!(launch.iter().any(|(_, a)| *a == MenuAction::ToggleFavorite));
        assert!(
            !launch.iter().any(|(_, a)| *a == MenuAction::Reveal),
            "解析不到 exe 就不该给「打开位置」"
        );
        assert!(
            !launch.iter().any(|(_, a)| *a == MenuAction::RemoveHistory),
            "不在历史里不给删除项"
        );

        let path = app.menu_for(1);
        assert!(path.iter().any(|(_, a)| *a == MenuAction::Reveal));
        assert!(!path.iter().any(|(_, a)| *a == MenuAction::RunAsAdmin));

        let help = app.menu_for(2);
        assert!(help.is_empty(), "命令列表没有可做的菜单项：{help:?}");
    }

    /// 「从最近记录移除」：只删 `history.json`，不关面板，列表跟着刷新
    #[test]
    fn menu_remove_history_drops_the_entry() {
        let mut app = app();
        let target = Item::new(
            Kind::Dir,
            vec!["tmp".to_string()],
            Action::Open(PathBuf::from(r"C:\tmp")),
        );
        app.items = vec![target.clone()];
        app.history = vec![history::Entry {
            line: "z C:\\tmp".to_string(),
            item: Some(target),
            hits: 3,
            last_used: 1,
        }];
        assert!(
            app.menu_for(0)
                .iter()
                .any(|(_, a)| *a == MenuAction::RemoveHistory)
        );

        let hide = app.run_menu(0, MenuAction::RemoveHistory);
        assert!(!hide, "删历史不该关面板");
        assert!(app.history.is_empty());
    }

    #[test]
    fn prefill_colon_setting() {
        let mut cfg = Config::default();
        cfg.general.prefill_colon = true;
        let mut app = App::new(cfg, Theme::default());

        assert_eq!(app.input, ":");
        app.refresh();
        assert_eq!(app.active_keyword(), ":");

        // 输入内容后按 Esc：回到 `:`，而不是隐藏
        app.insert_char('a');
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.input, ":");
        assert!(!app.should_hide);

        // 已经在 `:` 上再按 Esc 才隐藏
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(app.should_hide);
    }

    #[test]
    fn opens_with_home_provider() {
        let mut app = app();
        assert_eq!(app.input, "");
        assert_eq!(app.prefix_end, None);

        app.refresh();
        // 空输入 → 开屏内容（收藏 + 最近命令）
        assert_eq!(app.active_keyword(), "home");

        // 一开始打字就回到正常解析
        app.insert_char('c');
        assert_ne!(app.active_keyword(), "home");
    }

    #[test]
    fn history_walks_back_and_forth() {
        let mut app = app();
        app.set_input("go proj".to_string());

        app.history_prev(); // 最新的
        assert_eq!(app.input, "app code");
        app.history_prev(); // 更早的
        assert_eq!(app.input, "报告");
        app.history_prev(); // 到头了，停住
        assert_eq!(app.input, "报告");

        app.history_next();
        assert_eq!(app.input, "app code");
        app.history_next(); // 回到进入历史前正在输的内容
        assert_eq!(app.input, "go proj");
        assert_eq!(app.history_cursor, None);
    }

    #[test]
    fn editing_exits_history_mode() {
        let mut app = app();
        app.history_prev();
        assert!(app.history_cursor.is_some());

        app.insert_char('x');
        assert_eq!(app.history_cursor, None);
        assert_eq!(app.draft, "");

        // 重新浏览时从最新一条开始（替换掉刚编辑过的内容），而不是接着旧游标
        app.history_prev();
        assert_eq!(app.input, "app code");
        assert_eq!(app.history_cursor, Some(0));
    }

    #[test]
    fn completion_offers_commands_after_colon() {
        let mut app = app();
        app.set_input(":".to_string());
        let candidates = app
            .completion
            .as_ref()
            .map(|c| c.candidates.clone())
            .unwrap_or_default();
        assert!(candidates.iter().any(|c| c == "app"));

        app.set_input(":ap".to_string());
        let comp = app.completion.clone().expect("应该有补全候选");
        assert_eq!(comp.candidates.first().map(String::as_str), Some("app"));

        // Tab 之后输入变成 `:app`，并且可以继续循环
        app.complete();
        assert_eq!(app.input, ":app");
        assert!(app.completion.is_some());
    }

    #[test]
    fn no_completion_in_argument_position() {
        let mut app = app();
        app.set_input(":app code".to_string());
        assert!(app.completion.is_none());
    }

    /// 前缀是 `@` 的 App（用来测 `@app:ad` 这种写法）
    fn app_with_prefix(prefix: &str) -> App {
        let mut cfg = Config::default();
        cfg.general.command_prefix = prefix.to_string();
        cfg.general.completion = true; // 同上：测补全时要开
        App::new(cfg, Theme::default())
    }

    /// 补全默认关：不打开配置时 `completion` 永远是 `None`（连 Tab 都没得循环）
    #[test]
    fn completion_is_off_by_default() {
        let mut app = App::new(Config::default(), Theme::default());
        app.set_input("@".to_string());
        assert!(app.completion.is_none(), "默认配置不该算候选");

        // 打开开关就有（证明只是被开关挡住，逻辑没坏）
        let mut cfg = Config::default();
        cfg.general.command_prefix = "@".to_string();
        cfg.general.completion = true;
        let mut app = App::new(cfg, Theme::default());
        app.set_input("@".to_string());
        assert!(app.completion.is_some(), "打开 completion 后应该有候选");
    }

    #[test]
    fn flags_complete_with_colon_separator() {
        let mut app = app_with_prefix("@");
        app.set_input("@app:ad".to_string());

        let comp = app.completion.clone().expect("@app:ad 应该有候选");
        assert_eq!(comp.candidates.first().map(String::as_str), Some("admin"));

        app.complete();
        assert_eq!(app.input, "@app:admin");
    }

    #[test]
    fn flags_complete_with_prefix_separator() {
        let mut app = app_with_prefix("@");
        app.set_input("@app@ad".to_string());

        let comp = app.completion.clone().expect("@app@ad 应该有候选");
        assert_eq!(comp.candidates.first().map(String::as_str), Some("admin"));

        app.complete();
        assert_eq!(app.input, "@app@admin");
    }

    #[test]
    fn flags_are_completed() {
        let mut app = app();
        app.set_input(":web:we".to_string());
        let comp = app.completion.clone().expect("应该补全修饰符");
        assert_eq!(comp.candidates.first().map(String::as_str), Some("week"));
    }

    /// 补全候选要跟着 provider 走，不能所有命令都列同一套修饰符
    #[test]
    fn flag_candidates_depend_on_provider() {
        let mut app = app();

        app.set_input(":web:".to_string());
        let web = app.completion.clone().expect(":web: 应该有候选");
        assert_eq!(web.candidates, vec!["url", "title", "week", "month", "all"]);

        // `admin` 是 app / all 的修饰符，不该出现在 web 里
        assert!(!web.candidates.iter().any(|flag| flag == "admin"));

        app.set_input(":app:".to_string());
        let launch = app.completion.clone().expect(":app: 应该有候选");
        assert_eq!(launch.candidates, vec!["admin"]);

        app.set_input(":z:".to_string());
        let go = app.completion.clone().expect(":z: 应该有候选");
        assert_eq!(go.candidates, vec!["yazi", "pi", "code"]);

        // `:ev` 不认修饰符：不该冒出别的命令的候选
        app.set_input(":ev:".to_string());
        assert!(app.completion.is_none(), ":ev: 不该有修饰符候选");
    }

    /// 多个修饰符之后再补全：不能退回 KNOWN_FLAGS 把别的命令的修饰符列出来
    #[test]
    fn flag_candidates_stay_with_provider_after_two_flags() {
        let mut app = app();
        app.set_input(":web:month:".to_string());
        let comp = app.completion.clone().expect(":web:month: 应该有候选");
        for stray in ["code", "yazi", "admin", "pi", "new"] {
            assert!(
                !comp.candidates.iter().any(|c| c == stray),
                "不该出现别的命令的修饰符：{stray}"
            );
        }
        assert!(comp.candidates.iter().any(|c| c == "week"));
        // month 已经写过了，不该再推荐
        assert!(!comp.candidates.iter().any(|c| c == "month"));
    }

    /// 带控件的列表：id 故意不存在，测试里不会真的改系统设置
    fn app_with_controls() -> App {
        use crate::providers::{Action, Kind};

        let mut app = app();
        app.items = vec![
            Item::with_control(
                Kind::Switch,
                vec!["Dark mode".to_string(), "Appearance".to_string()],
                Action::SetControl {
                    id: "__test_toggle__".to_string(),
                    value: String::new(),
                },
                Control::Toggle { value: true },
            ),
            Item::with_control(
                Kind::Switch,
                vec!["Brightness".to_string(), "Display".to_string()],
                Action::SetControl {
                    id: "__test_number__".to_string(),
                    value: String::new(),
                },
                Control::Number {
                    value: 80,
                    min: 0,
                    max: 100,
                    step: 10,
                    suffix: "%".to_string(),
                },
            ),
        ];
        app.loaded = true;
        app.list_state.select(Some(0));
        app
    }

    #[test]
    fn enter_applies_control_without_hiding() {
        let mut app = app_with_controls();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!app.should_hide, "控件不应该隐藏面板");
        assert!(app.applying, "已经发出写请求");
    }

    #[test]
    fn arrows_adjust_control_instead_of_moving_cursor() {
        let mut app = app_with_controls();
        app.list_state.select(Some(1));

        let before = app.cursor;
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(app.cursor, before, "调整数值时不应该移动光标");
        assert!(matches!(
            app.items[1].control,
            Control::Number { value: 90, .. }
        ));

        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(matches!(
            app.items[1].control,
            Control::Number { value: 80, .. }
        ));
    }

    #[test]
    fn unavailable_control_does_not_send_request() {
        let mut app = app_with_controls();
        app.items[0].control = Control::Unavailable;
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        assert!(!app.applying);
        assert!(app.status.as_ref().is_some_and(|(_, error)| *error));
        assert!(!app.should_hide);
    }

    #[test]
    fn default_selection_skips_the_clipboard_row() {
        // 开屏第一行是「剪贴板」时不能抢默认选中，否则唤起后随手回车就误跳
        let clip = Item::new(
            Kind::Clip,
            vec!["Themes".to_string(), r"C:\Users\me".to_string()],
            Action::Open(r"C:\Users\me\Themes".into()),
        );
        let favorite = Item::new(
            Kind::App,
            vec!["Code".to_string(), "code".to_string()],
            Action::Launch {
                command: "code".to_string(),
                args: Vec::new(),
                elevated: false,
            },
        );

        assert_eq!(default_selection(&[clip.clone(), favorite.clone()]), 1);
        assert_eq!(default_selection(&[favorite.clone()]), 0);
        // 只有一条时不能选中不存在的下标
        assert_eq!(default_selection(&[clip]), 0);
    }

    #[test]
    fn empty_args_history_line_keeps_the_concrete_target() {
        // `@z` 读剪贴板跳过去的目录：历史里得带上实际路径，
        // 否则多次执行会互相覆盖、Ctrl+↑ 回放也没意义
        let dir = Item::new(
            Kind::Dir,
            vec!["Themes".to_string(), r"C:\Users\me".to_string()],
            Action::Open(r"C:\Users\me\Themes".into()),
        );
        assert_eq!(
            history_line("@z", "", Some(&dir), '@', &[]),
            r"@z C:\Users\me\Themes"
        );
        // 修饰符也要带上（`:z:yazi` 回放还得用 yazi 开）
        assert_eq!(
            history_line("@z:yazi", "", Some(&dir), '@', &["yazi".to_string()]),
            r"@z:yazi C:\Users\me\Themes"
        );

        // 自己打了参数：原样保留用户的输入
        assert_eq!(
            history_line("@z theme", "theme", Some(&dir), '@', &[]),
            "@z theme"
        );

        // 编不出可重放行的（`:blog` 停服务这类）保持原样，不凭空造历史
        let stop = Item::new(
            Kind::Setting,
            Vec::new(),
            Action::ServeStop {
                port: 5173,
                name: "管理页".to_string(),
            },
        );
        assert_eq!(history_line("@blog", "", Some(&stop), '@', &[]), "@blog");
    }

    /// 定位成功后的收尾要和回车一致：记历史 + 隐藏。
    ///
    /// 曾经只留一句 status、面板不关（焦点其实已经交给资源管理器了），
    /// 历史也不记 —— `Ctrl+E` 定位过的东西永远进不了 `Ctrl+↑`。
    #[test]
    fn ctrl_e_finishes_like_enter() {
        use crate::providers::{Action, Kind};

        let mut app = app();
        // 非开屏：历史记的是输入行本身（和回车一致）
        app.input = "@ev a.pdf".to_string();
        app.args = "a.pdf".to_string();
        let item = Item::new(
            Kind::File,
            vec!["a.pdf".to_string(), r"D:\Archive".to_string()],
            Action::Open(r"D:\Archive\a.pdf".into()),
        );

        app.finish_open(item);

        assert!(app.should_hide, "定位后要把屏幕让给资源管理器");
        assert_eq!(app.history[0].line, "@ev a.pdf");
    }

    /// 开屏（输入框空着）里按 `Ctrl+E`：没有输入行，按条目本身累加次数
    #[test]
    fn ctrl_e_at_home_counts_as_one_use() {
        use crate::providers::{Action, Kind};

        let item = Item::new(
            Kind::File,
            vec!["a.pdf".to_string(), r"D:\Archive".to_string()],
            Action::Open(r"D:\Archive\a.pdf".into()),
        );

        let mut app = app();
        assert!(app.at_home());
        app.history = vec![history::Entry {
            line: r"@z D:\Archive\a.pdf".to_string(),
            item: Some(item.clone()),
            hits: 1,
            last_used: 0,
        }];

        app.finish_open(item);

        assert!(app.should_hide);
        assert_eq!(app.history.len(), 1, "应该累加，不是另记一条");
        assert_eq!(app.history[0].hits, 2);
    }

    /// 没有路径可定位的条目（网址 / 命令 / 控件）：给提示，不要静默无反应
    #[test]
    fn ctrl_e_on_a_row_without_a_path_says_so() {
        use crate::providers::{Action, Kind};

        let mut app = app();
        app.items = vec![Item::new(
            Kind::Web,
            vec!["https://example.com".to_string(), "example".to_string()],
            Action::OpenUrl("https://example.com".to_string()),
        )];
        app.loaded = true;
        app.list_state.select(Some(0));

        app.on_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));

        assert!(!app.should_hide, "没定位成功不该关面板");
        assert!(app.status.as_ref().is_some_and(|(_, error)| *error));
    }

    // ---------------- 输入框：选区 / 词跳 / 剪贴板 ----------------

    /// Shift+← 建选区，再 Shift+→ 收缩；回到锚点选区就没了
    #[test]
    fn shift_arrows_extend_and_shrink_selection() {
        let mut app = app();
        app.set_input("hello".to_string());
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(app.selection(), Some((4, 5)));
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert_eq!(app.selection(), Some((3, 5)));
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.selection(), Some((4, 5)));
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.selection(), None, "回到锚点应该没有选区");
    }

    /// 不带 Shift 的方向键：撤销选区
    #[test]
    fn plain_arrow_drops_the_selection() {
        let mut app = app();
        app.set_input("hello".to_string());
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        assert!(app.selection().is_some());
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.selection(), None);
        assert_eq!(app.cursor, 2);
    }

    /// Ctrl+← 按段跳路径：`\` `.` `:` 也算分隔，不会把一整条路径当一块
    #[test]
    fn ctrl_left_jumps_path_segments() {
        let mut app = app();
        app.set_input(r":z C:\Users\Agustin".to_string());
        assert_eq!(app.cursor, 19);
        let mut stops = Vec::new();
        for _ in 0..3 {
            app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
            stops.push(app.cursor);
        }
        // 19 -> Agustin 开头(12) -> 反斜杠前(11) -> Users 开头(6)
        assert_eq!(stops, vec![12, 11, 6]);
    }

    /// 有选区时输入字符 = 替换选区（和任何编辑器一致）
    #[test]
    fn typing_replaces_the_selection() {
        let mut app = app();
        app.set_input("hello".to_string());
        app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        app.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
        assert_eq!(app.selected_text().as_deref(), Some("he"));

        app.insert_char('X');
        assert_eq!(app.input, "Xllo");
        assert_eq!(app.cursor, 1);
        assert_eq!(app.selection(), None);
    }

    /// Ctrl+A 全选，Backspace 一次清空
    #[test]
    fn select_all_then_backspace_clears_input() {
        let mut app = app();
        app.set_input("abc".to_string());
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.selection(), Some((0, 3)));

        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.input, "");
        assert_eq!(app.cursor, 0);
    }

    /// Ctrl+C 不再是退出（不然没法复制）；退出改用 Ctrl+Q。
    ///
    /// 输入为空时不会真去写系统剪贴板，测试没有副作用。
    #[test]
    fn ctrl_c_copies_and_ctrl_q_quits() {
        let mut app = app();
        app.set_input(String::new());
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!app.should_quit, "Ctrl+C 已经改成复制了");
        assert!(app.status.as_ref().is_some_and(|(_, error)| *error));

        app.on_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert!(app.should_quit);
    }

    /// 中文串是一个词：Ctrl+← 不该把它拆成单字
    #[test]
    fn ctrl_left_treats_chinese_run_as_one_word() {
        let mut app = app();
        app.set_input(":z 报告 第一期".to_string());
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(app.cursor, 6, "「第一期」开头在 6");
        app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        assert_eq!(app.cursor, 3, "「报告」开头在 3");
    }

    /// chip 与「列表切 provider」同一时刻出现：关键字一命中就成块，不等空格
    #[test]
    fn chip_appears_as_soon_as_provider_matches() {
        let mut app = app_with_prefix("@");

        app.set_input("@z".to_string());
        assert_eq!(app.chip_end, Some(2), "命中 provider 就已经切到 z，chip 必须同步");
        assert_eq!(app.chip_text().as_deref(), Some("@z"));
        assert_eq!(app.chip_keyword(), Some("z"));

        app.set_input("@z ".to_string());
        assert_eq!(app.chip_end, Some(2), "空格不改变 chip 范围");

        // 关键字没打全 / 只打了前缀：都还是文字（列表也是命令列表）
        app.set_input("@p".to_string());
        assert_eq!(app.chip_end, None);
        app.set_input("@".to_string());
        assert_eq!(app.chip_end, None);

        // 打错关键字：退回普通文字（和列表退回命令列表一致）
        app.set_input("@zx".to_string());
        assert_eq!(app.chip_end, None);

        // 带修饰符时整体成一块（`@z:yazi` 不该拆成两半）
        app.set_input("@z:yazi".to_string());
        assert_eq!(app.chip_end, Some(7));
        app.set_input("@z:yazi:code".to_string());
        assert_eq!(app.chip_end, Some(12), "chip 跟着修饰符一起变长");

        // 不是命令：一律没有 chip
        app.set_input("随便写点东西 ".to_string());
        assert_eq!(app.chip_end, None);
    }

    /// chip **只是渲染**（GUI 画胶囊）：光标能进块内、退格逐字删。
    /// 2026-11-19 用户反馈：「原子化还是就只要有一个胶囊的渲染，不用作为一个整体」。
    #[test]
    fn chip_is_only_visual_for_editing() {
        let mut app = app_with_prefix("@");
        app.set_input("@z abc".to_string());

        // 光标能一直退到行首（以前会被夹在 2）
        for _ in 0..10 {
            app.on_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        assert_eq!(app.cursor, 0, "光标能进 `@z` 内部");

        // 退格逐字删：`@z abc` → `@z ab`，关键字还在，胶囊照旧
        let mut app = app_with_prefix("@");
        app.set_input("@z abc".to_string());
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(app.input, "@z ab");
        assert_eq!(app.chip_end, Some(2), "关键字完整时胶囊照旧");

        // 把关键字也删掉之后胶囊自然消失（`parse` 不再命中 provider）
        for _ in 0..6 {
            app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        assert_eq!(app.input, "");
        assert_eq!(app.chip_end, None);
    }

    /// 反向跳词（Ctrl+Backspace / Ctrl+←）不再被 chip 拦住
    #[test]
    fn chip_does_not_block_word_jumps() {
        let mut app = app_with_prefix("@");
        app.set_input("@z abc".to_string());

        app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert_eq!(app.cursor, 0, "Home 到行首");

        app.set_input("@z abc".to_string());
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL));
        assert_eq!(app.input, "@z ", "第一次删 abc");
        // 再按一次：按词边界删掉 `z ` 两格（不再整块跳到空）
        app.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL));
        assert_eq!(app.input, "@");
    }
}
