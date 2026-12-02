//! GPUI 版自绘面板。
//!
//! 分工（与 TUI 的关系）：
//! - `App`、provider、`exec`、`history` —— **原样复用**，一行不改
//! - `ui.rs` —— TUI 专用（ratatui Frame），这里不碰
//! - 本模块只负责把 `App` 的状态画成原生窗口：输入行 / 分隔线 / 结果列表 / 状态栏
//!
//! 窗口形态（2026-11-17 实测决定）：
//! - `WindowKind::Normal` + `titlebar.appears_transparent` —— 有 `WS_THICKFRAME`
//!   可拖边缩放、无可见标题栏；`PopUp` 虽然天然不进任务栏，但 `dwstyle = 0`
//!   根本不可缩放
//! - 创建后再把 `WS_EX_APPWINDOW` 换成 `WS_EX_TOOLWINDOW`（[`make_overlay_window`]），
//!   否则会占任务栏 / 出现在 Alt-Tab
//! - GPUI 的窗口类名是全框架共用的 `Zed::Window`，所以 `find_panel` 只能靠
//!   **进程名 + 窗口标题**认人

pub mod icon;
mod acrylic;
pub mod appicon;
mod favicon;
mod frame;
mod glyphs;
mod steamicon;
mod input;
mod keys;
mod style;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use gpui::{
    AnyElement, AppContext as _, Bounds, Context, FocusHandle, KeyDownEvent, Render, Rgba,
    RenderImage, ScrollDelta, ScrollWheelEvent, TitlebarOptions, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, img, point,
    prelude::*, px, relative, size,
};
use crate::app::App;
use crate::config::Config;
use crate::i18n;
use crate::providers::{Action, Item, Kind};
use crate::theme::Theme;
use crate::util::PanelKind;

use style::Palette;

/// 窗口标题：`find_panel` / `is_panel_title` 都认它，别随便改。
const WINDOW_TITLE: &str = "tupa-launcher";

/// 图标提取线程数。3 条是实测取衡：首批 8–13 行的总耗时从约 1s 降到 ~0.3s，
/// 再多也只是抢 SHELL 内部锁（`GetImage` 本身不是 CPU 密集）。
const ICON_WORKERS: usize = 3;

pub fn run(cfg: Config, theme: Theme) -> Result<()> {
    // 已经开着就叫到前面，别开第二个
    #[cfg(windows)]
    if focus_existing() {
        return Ok(());
    }

    let opacity = cfg.gui.opacity.clamp(0.3, 1.0);
    let animations = cfg.gui.animations;
    // 亚克力：GPUI 的 `Blurred` 走 WinRT `HostBackdropBrush`（见 `src/gui/acrylic.rs`）
    let acrylic_on = cfg.gui.acrylic;
    let always_on_top = cfg.gui.always_on_top;
    let rounded = cfg.gui.rounded;
    // 默认 `favicon`：抓站点图标，拉不到回落成地球。`globe` 就完全不联网
    let web_favicon = !cfg.gui.web_icons.eq_ignore_ascii_case("globe");
    // `[[apps]] icon = "..."`：自动解析推不出来的条目（比如跑在 wt.exe 里的 pi）
    let custom_icons: HashMap<String, PathBuf> = cfg
        .apps
        .iter()
        .filter_map(|entry| {
            let icon = entry.icon.as_ref()?;
            Some((entry.command.clone(), PathBuf::from(icon)))
        })
        .collect();
    let app = App::new(cfg, theme);

    gpui::Application::new().run(move |cx| {
        // 尺寸与 TUI 面板对齐（屏幕的 62%×55%），居中放在主屏上。
        // GlazeWM 那边这条规则是 `ignore`（面板是浮层，不该进 tiling / 不归 workspace 管），
        // 所以位置和大小由这里说了算。
        let display = cx.primary_display();
        let (bounds, max_height) = match &display {
            Some(display) => {
                let area = display.bounds();
                let screen_w = f32::from(area.size.width);
                let screen_h = f32::from(area.size.height);
                let width = screen_w * style::WIDTH_RATIO;
                let height = screen_h * style::HEIGHT_RATIO;
                // 不居中：像命令面板那样靠上（居中时窗口一展开就滑到屏幕中间，
                // 与鼠标/视线焦点差得远）。水平居中，顶部留 12% 屏高。
                let origin = point(
                    area.origin.x + px((screen_w - width) / 2.0),
                    area.origin.y + px(screen_h * style::TOP_RATIO),
                );
                (
                    Bounds::new(origin, size(px(width), px(height))),
                    screen_h * style::MAX_HEIGHT_RATIO,
                )
            }
            None => (
                Bounds::centered(
                    None,
                    size(px(style::DEFAULT_WIDTH), px(style::DEFAULT_HEIGHT)),
                    cx,
                ),
                style::DEFAULT_HEIGHT,
            ),
        };
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(WINDOW_TITLE.into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                kind: WindowKind::Normal,
                is_resizable: true,
                is_minimizable: true,
                focus: true,
                // 只用 Transparent（纯 alpha）/ Blurred（WinRT HostBackdrop 亚克力）。
                window_background: if acrylic_on && acrylic::transparency_available() {
                    WindowBackgroundAppearance::Blurred
                } else if opacity < 1.0 {
                    WindowBackgroundAppearance::Transparent
                } else {
                    WindowBackgroundAppearance::Opaque
                },
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    Panel::new(
                        app,
                        Surface {
                            opacity,
                            animations,
                            always_on_top,
                            acrylic: acrylic_on,
                            rounded,
                            web_favicon,
                        },
                        custom_icons,
                        max_height,
                        window,
                        cx,
                    )
                })
            },
        );
        if let Err(error) = result {
            eprintln!("[tupa-launcher] 创建 GPUI 窗口失败：{error:#}");
            cx.quit();
            return;
        }
        cx.activate(true);
    });

    Ok(())
}

/// 面板根 view
struct Panel {
    app: App,
    palette: Palette,
    focus: FocusHandle,
    /// 垂直滚动：当前位置 / 目标位置（逻辑像素，自己插值才算平滑）
    scroll_y: f32,
    scroll_target: f32,
    /// 列表可视区高度与最大滚动量（每帧由 list_area 算好）
    scroll_viewport: f32,
    scroll_max: f32,
    /// 是否开动画（`[gui] animations`）
    animations: bool,
    /// 窗口外观（圆角 / 置顶）是否已经应用过；首帧渲染时才做
    frame_applied: bool,
    /// `[gui] always_on_top`
    always_on_top: bool,
    /// `[gui] acrylic`
    acrylic_on: bool,
    /// `[gui] rounded`：外框是否圆角
    rounded: bool,
    /// 选框滑动的当前 y / 目标 y（像素）
    marker_y: f32,
    marker_target: f32,
    /// 本次滑动的起点与起始时刻（固定时长 ease-out）
    marker_from: f32,
    marker_start: std::time::Instant,
    /// 滚动同理：起点与起始时刻。**与选框用同一个进度**，否则两者会脉动。
    scroll_from: f32,
    scroll_start: std::time::Instant,
    /// 选框是否正在滑动（滑动期间 chip 不点亮，落地后再渐变成彩色）
    marker_moving: bool,
    /// 上一次选中项（它需要在滑动开始时从彩色渐隐回灰）
    chip_from: Option<usize>,
    /// 开始滑动的时刻 / 选框落地的时刻（chip 渐变的两端）
    chip_fade_start: std::time::Instant,
    chip_settled_at: std::time::Instant,
    /// 光标滑动的当前 x / 目标 x（像素）
    caret_x: f32,
    caret_target: f32,
    /// 光标块的高度与上边界（按字体 ascent/descent 算，和文本行严格对齐）
    caret_height: f32,
    caret_top: f32,
    /// 上一帧的选中项，用来判断要不要跟随滚动
    last_selected: Option<usize>,
    /// 滚动条 / 列表用的「累积不到一行就先存着」（滚轮 + 触控板）
    wheel_accum: f32,
    /// `?` 打开的快捷键帮助浮层
    help: bool,
    /// 帮助浮层切隐的瞬间屏蔽一下文本输入。
    ///
    /// `?` 是 Shift+/ 打出来的：`WM_KEYDOWN` 先到 `handle_key`（打开帮助），
    /// 紧接着同一按键的 `WM_CHAR` 会走 `EntityInputHandler::replace_text_in_range`
    /// 把 `?` 插进输入框。设一个短窗口（60ms）把这个字符吞掉——
    /// 既盖住「`?` 打开帮助」，也盖住「帮助开着时按任意键关闭」。
    text_block: Option<std::time::Instant>,
    /// 光标是否显示（500ms 翻转一次，模拟闪烁）
    cursor_on: bool,
    /// 下一次翻转光标的时间点（移动光标后重置，让它先亮着）
    blink_at: std::time::Instant,
    /// 输入法预编辑：`(起始字符下标, 文本)`，还没上屏的拼音
    preedit: Option<(usize, String)>,
    /// 紧凑态下按 ↓ 手动展开的开屏列表（收藏 + 最近命令）
    hint_open: bool,
    /// 上一次看到的「窗口是否有系统焦点」。只用来在**变化时**推一帧：
    /// 窗口失焦要立刻把绿条 / 提示符变灰，不能等下一次交互才重绘。
    window_active: bool,
    /// 列表模式：输入框失焦，键全部作用于列表（↑↓ / Enter / 空格开菜单）。
    ///
    /// 用户 2026-11-19 的要求：「列表区和输入框分开，操作列表时输入框失焦，Esc 回输入框」。
    /// 这样空格才能当菜单键（输入模式下空格还是分隔符）。
    /// 进入：输入模式下按 `↓`（沿用「展开列表」的手感）；`↑` 只负责进模式 + 向上移动。
    list_mode: bool,
    /// 右键菜单（鼠标右键或列表模式空格打开）。菜单项每次从 `app.menu_for(row)` 现取
    /// （不缓存），这样收藏状态、历史变化都能实时反映到菜单上。
    menu: Option<MenuState>,
    /// 上一次看到的「输入是否为空」（紧凑态自动收回的判断基准）。
    ///
    /// 不能每帧「空了就收回」—— 按 ↓ 展开时输入本来就是空的；只能在
    /// **非空 → 空**这个跳变上收回。`handle_key` 里那条只能盖住键盘路径，
    /// IME 提交 / 粘贴清空 / 点列表之类不走它。
    was_empty: bool,
    /// 上一帧算出来的行宽（左右滚动要用）
    row_metrics: RowMetrics,
    /// 窗口 DPI 缩放（改高度时要把逻辑像素换成物理像素）
    scale: f32,
    /// 面板背景不透明度（来自 `[gui] opacity`）
    opacity: f32,
    /// 窗口高度上限（逻辑像素；屏幕的 55%，再高就顶到任务栏了）
    max_height: f32,
    /// 应用图标缓存：配置里的 `command`（含 `.lnk`）→ 图标。
    /// **提取失败也存 `None`**，否则裸命令（`wt` / `ms-settings:`）每次刷新都重跑 COM。
    /// 只在 worker 线程把结果送回来时写（见 `Panel::new` 里的 icon worker）。
    icons: HashMap<String, Option<Arc<RenderImage>>>,
    /// 图标提取任务队列（渲染线程 → 常驻 worker 线程）
    icon_task_tx: std::sync::mpsc::Sender<(String, Option<PathBuf>, String)>,
    /// worker 提取完的图标（失败也回，记进 `icons` 防重试）
    icon_rx: std::sync::mpsc::Receiver<(String, Option<Arc<RenderImage>>)>,
    /// 已排队的 `command`：同一行只排一次
    icon_pending: HashSet<String>,
    /// `[gui] web_icons = "favicon"`：网页行抓站点图标
    web_favicon: bool,
    /// 域名 → favicon 位图（拉到的才会进来）
    favicons: HashMap<String, Arc<RenderImage>>,
    /// 已发起请求的域名：失败的也算（空缓存文件就是「别重试」的标记）
    favicon_pending: HashSet<String>,
    favicon_tx: std::sync::mpsc::Sender<(String, Option<Arc<RenderImage>>)>,
    favicon_rx: std::sync::mpsc::Receiver<(String, Option<Arc<RenderImage>>)>,
    /// 选中行变化的时间点（驱动左右滚动）
    scroll_started: std::time::Instant,
    /// 列表展开的时间点（驱动淡入）
    reveal_started: std::time::Instant,
    /// 上一帧是不是紧凑形态（用来检测「刚展开」）
    was_compact: bool,
    /// 上一次写进调试日志的结果条数（`TUPA_GUI_LOG=<路径>` 时生效）
    logged_rows: usize,
    /// 上一次写进调试日志的输入框内容
    logged_input: String,
    /// 状态栏临时提示的文本 + 首次看到它的时间（超过 `STATUS_HOLD` 就清掉）
    status_seen: Option<(String, std::time::Instant)>,
    /// `[[apps]] icon = "..."` 指定的自定义图标（key = command）
    custom_icons: HashMap<String, PathBuf>,
    /// 系统暂时不能做亚克力（节能模式 / 关了透明效果）时自己铺不透明底色
    opaque_fallback: bool,
    /// 需要重新下发一次 accent policy（透明可用性刚发生变化）
    acrylic_refresh: bool,
    /// 正在后台从 Steam CDN 拉封面的命令（避免重复发请求）
    steam_pending: HashSet<String>,
    steam_tx: std::sync::mpsc::Sender<(String, Option<Arc<RenderImage>>)>,
    steam_rx: std::sync::mpsc::Receiver<(String, Option<Arc<RenderImage>>)>,
    /// 轮询循环（[`Panel::start_poll`]）是否还活着。
    ///
    /// GPUI 的 `spawn_in` future 只剩一个退出路径：`this.update` 返回 `Err`（窗口 / view
    /// 弱引用失效）。它一退出，图标回填 / 光标闪烁 / 状态提示回落全部停摆，面板却看上去
    /// 还在（2026-11-23 开机后实测：窗口可见，连拍 4 张截图 md5 完全相同）。
    /// `render` 里发现它是 false 就重起一条（[`Panel::ensure_poll`]）。
    poll_alive: Arc<std::sync::atomic::AtomicBool>,
    /// 上一次起轮询的时刻（重启节流用）
    poll_started_at: Option<std::time::Instant>,
    /// 已排队的下一帧 resize 目标高度（避免异步 SetWindowPos 落地前每帧重复派发）
    pending_resize: Option<f32>,
    /// `app.pending` 首次变成 true 的时间（防止在查询返回前用过期列表撑大/缩回窗口）
    pending_since: Option<std::time::Instant>,
    /// 上一帧是否因等待快速查询而暂缓了窗口高度变更
    holding_resize: bool,
}

/// 面板的外观开关（`[gui]` 里那几项），打包传进来免得 `Panel::new` 参数爆炸。
#[derive(Clone, Copy)]
struct Surface {
    opacity: f32,
    animations: bool,
    always_on_top: bool,
    acrylic: bool,
    rounded: bool,
    /// `[gui] web_icons = "favicon"`：网页行抓站点图标（后台线程，见 [`favicon`]）
    web_favicon: bool,
}

impl Panel {
    fn new(
        mut app: App,
        surface: Surface,
        custom_icons: HashMap<String, PathBuf>,
        max_height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Surface {
            opacity,
            animations,
            always_on_top,
            acrylic: acrylic_on,
            rounded,
            web_favicon,
        } = surface;
        // favicon 在后台线程抓（WinHTTP 是阻塞的），结果从 channel 回主线程
        let (favicon_tx, favicon_rx) = std::sync::mpsc::channel();
        let (steam_tx, steam_rx) = std::sync::mpsc::channel();
        // 应用图标提取单独一个常驻 worker 线程：SHELL `GetImage` + GDI 是阻塞调用，
        // 在渲染线程上会把首帧和**每一次按键**顶住（2026-11-20 的「刚打开时输入卡」）。
        // 行上先用 chip / Nerd 字形当占位，图标回来 notify 一次重绘。
        // 注意 `ensure_thread_com` 必须在这个线程里调 —— 进程级 `Once` 会被先到者占住。
        let (icon_task_tx, icon_task_rx) =
            std::sync::mpsc::channel::<(String, Option<PathBuf>, String)>();
        let (icon_tx, icon_rx) = std::sync::mpsc::channel();
        // 三条线程共享一个任务队列：单条 `GetImage` 实测 6ms–450ms（wt / MSIX / `.lnk`
        // 首帧最慢），串行时首批十来行要 1s 以上，那段时间行上只有 chip。
        // 锁**只包 `recv`**：取到任务就松手，别的线程才能拿下一个 —— 包住处理就退化成串行。
        let icon_task_rx = Arc::new(Mutex::new(icon_task_rx));
        for _ in 0..ICON_WORKERS {
            let rx = icon_task_rx.clone();
            let tx = icon_tx.clone();
            std::thread::spawn(move || {
                appicon::ensure_thread_com();
                loop {
                    let task = {
                        let queue = rx.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        queue.recv()
                    };
                    let Ok((command, custom, title)) = task else {
                        break; // 发送端没了（面板关闭）
                    };
                    let icon = custom
                        .and_then(|path| appicon::load_image(&path))
                        .or_else(|| launch_icon(&command, &title));
                    if tx.send((command, icon)).is_err() {
                        break; // 面板没了
                    }
                }
            });
        }
        // 开屏（收藏 + 最近命令）要一次查询，provider 在工作线程里跑
        app.refresh();

        let palette = Palette::new(&app.theme).with_opacity(opacity);
        let focus = cx.focus_handle();
        window.focus(&focus);

        // 轮询循环：查询结果 / 图标 / favicon / Steam / 光标闪烁全在它里面。
        // 它一死面板就「看着还在、什么都不更新」，所以抽成方法让 `render` 能重起（`ensure_poll`）。
        let poll_alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        Self::start_poll(poll_alive.clone(), window, cx);

        Self {
            app,
            palette,
            focus,
            scroll_y: 0.0,
            scroll_target: 0.0,
            scroll_viewport: 0.0,
            scroll_max: 0.0,
            animations,
            frame_applied: false,
            always_on_top,
            rounded,
            acrylic_on,
            marker_y: 0.0,
            marker_target: 0.0,
            marker_from: 0.0,
            marker_start: std::time::Instant::now(),
            scroll_from: 0.0,
            scroll_start: std::time::Instant::now(),
            marker_moving: false,
            chip_from: None,
            chip_fade_start: std::time::Instant::now(),
            chip_settled_at: std::time::Instant::now(),
            caret_x: 0.0,
            caret_target: 0.0,
            caret_height: style::INPUT_SIZE,
            caret_top: (style::INPUT_HEIGHT - style::INPUT_SIZE) / 2.0,
            last_selected: None,
            help: false,
            text_block: None,
            wheel_accum: 0.0,
            cursor_on: true,
            blink_at: std::time::Instant::now() + Duration::from_millis(500),
            preedit: None,
            hint_open: false,
            window_active: true,
            list_mode: false,
            menu: None,
            was_empty: true,
            row_metrics: RowMetrics {
                title: 0.0,
                note: 0.0,
                state: 0.0,
                secondary: 0.0,
            },
            scale: 1.0,
            opacity,
            max_height,
            icons: HashMap::new(),
            icon_task_tx,
            icon_rx,
            icon_pending: HashSet::new(),
            web_favicon,
            favicons: HashMap::new(),
            favicon_pending: HashSet::new(),
            favicon_tx,
            favicon_rx,
            scroll_started: std::time::Instant::now(),
            reveal_started: std::time::Instant::now(),
            was_compact: true,
            logged_rows: usize::MAX,
            logged_input: String::new(),
            status_seen: None,
            custom_icons,
            opaque_fallback: !acrylic::transparency_available(),
            acrylic_refresh: false,
            steam_pending: HashSet::new(),
            steam_tx,
            steam_rx,
            poll_alive,
            poll_started_at: Some(std::time::Instant::now()),
            pending_resize: None,
            pending_since: None,
            holding_resize: false,
        }
    }

    /// 起一条后台轮询循环：查询结果 / 图标 / favicon / Steam 封面 / 光标闪烁全在它里面。
    ///
    /// **它是这些状态的唯一驱动**，一旦退出面板就「看着还在、什么都不更新」：
    /// 图标全是 chip、光标定住不闪、状态提示不回落、列表不再刷新（2026-11-23 开机后
    /// 实测：窗口可见，但连拍 4 张截图 md5 完全相同）。会让它退出的只有
    /// `this.update` 返回 `Err`（窗口 / view 的弱引用失效），所以 `render` 里发现
    /// `alive == false` 就重起一条（[`Panel::ensure_poll`]）。
    fn start_poll(
        alive: Arc<std::sync::atomic::AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        alive.store(true, std::sync::atomic::Ordering::Release);
        debug_log("poll: start");
        // 后台结果走 mpsc（`App::drain_events`），GPUI 没有 channel 唤醒，
        // 只能轻量轮询：查询中 16ms，空闲 120ms。拿到结果就 notify 一次。
        cx.spawn_in(window, async move |this, cx| {
            // 自测开关：`TUPA_POLL_SELFTEST=1` 时让第一条循环立刻退出，用来验证
            // `render` 里的自愈（`ensure_poll`）真能把链续上。出现且只出现一次。
            if std::env::var("TUPA_POLL_SELFTEST").is_ok() {
                static FAULTED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !FAULTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    alive.store(false, std::sync::atomic::Ordering::Release);
                    debug_log("poll: selftest 注入故障，主动退出");
                    return;
                }
            }
            // 初始就是 pending：上面刚调过 `app.refresh()`，第一轮要尽早取结果，
            // 别先睡 120ms 才去 drain（呼出时列表白白空一瞬）
            let mut pending = true;
            let mut styled = false;
            loop {
                // 只负责后台查询结果的轮询；动画改由 `on_next_frame` 跟着 vsync 跑
                let delay = if pending { 16 } else { 120 };
                cx.background_executor()
                    .timer(Duration::from_millis(delay))
                    .await;


                // 窗口已经真正上屏了，这时改 EXSTYLE 才生效（APPWINDOW → TOOLWINDOW）
                if !styled {
                    styled = true;
                    #[cfg(windows)]
                    make_overlay_window();
                }

                // 窗口不激活时不闪（失焦还闪很分散注意力）：光标常亮，也不推帧。
                let active = cx.update(|window, _| window.is_window_active()).unwrap_or(true);

                match this.update(cx, |panel, cx| {
                    // 光标闪烁：到点就翻一次（移动光标后 `blink_at` 会被推后）
                    let now = std::time::Instant::now();
                    if panel.list_mode {
                        // 列表模式 = 输入框失焦：光标隐藏，也不重绘闪烁
                        if panel.cursor_on {
                            panel.cursor_on = false;
                            cx.notify();
                        }
                        panel.blink_at = now + Duration::from_millis(500);
                    } else if !active {
                        // 失焦直接藏光标（编辑器惯例），也不推帧
                        if panel.cursor_on {
                            panel.cursor_on = false;
                            cx.notify();
                        }
                        panel.blink_at = now + Duration::from_millis(500);
                    } else if now >= panel.blink_at {
                        panel.cursor_on = !panel.cursor_on;
                        panel.blink_at = now + Duration::from_millis(500);
                        cx.notify();
                    }

                    // 系统焦点变了就推一帧：失焦时绿条 / 提示符要立刻变灰
                    if panel.window_active != active {
                        panel.window_active = active;
                        cx.notify();
                    }

                    panel.app.tick += 1;

                    // 输入从「有字」变成「没字」就收回紧凑态（不管清空是怎么发生的：
                    // 退格 / Ctrl+A 删 / IME 提交 / 鼠标）。按 ↓ 展开时输入本来就空，
                    // 那时 `was_empty` 也是 true，不会把用户的展开又收回去。
                    let empty = panel.app.input.is_empty();
                    if empty && !panel.was_empty {
                        panel.hint_open = false;
                        cx.notify();
                    }
                    panel.was_empty = empty;

                    // 节能模式 / 关掉「透明效果」时 DWM 会把亚克力降级成不透明白底，
                    // 这时改由自己铺不透明底色（1.5 秒查一次，代价可忽略）
                    if panel.app.tick % 20 == 0 {
                        let opaque = !acrylic::transparency_available();
                        if opaque != panel.opaque_fallback {
                            panel.opaque_fallback = opaque;
                            panel.palette = Palette::new(&panel.app.theme)
                                .with_opacity(if opaque { 1.0 } else { panel.opacity });
                            // 光改底色不够：DWM 那边的 accent policy 也要重新下发，
                            // 否则从节能切回来时窗口还是黑底（用户 2026-11-18 反馈）
                            panel.acrylic_refresh = true;
                            cx.notify();
                        }
                    }

                    // 临时提示（「单行密度模式」「已复制」这类）只停 `STATUS_HOLD` 秒，
                    // 之后自动回落成 provider 描述 —— 否则要等下一次输入才会变。
                    if let Some((text, _)) = panel.app.status.as_ref() {
                        let now = std::time::Instant::now();
                        match &panel.status_seen {
                            Some((seen, at)) if seen == text => {
                                if now.duration_since(*at).as_secs_f32() >= style::STATUS_HOLD {
                                    panel.app.status = None;
                                    panel.status_seen = None;
                                    cx.notify();
                                }
                            }
                            // 新提示（或换了内容）：重新开始计时
                            _ => panel.status_seen = Some((text.clone(), now)),
                        }
                    } else {
                        panel.status_seen = None;
                    }

                    let was_pending = panel.app.pending;
                    let got_events = panel.app.drain_events();
                    // 图标 / favicon / Steam 封面的收取抽成方法：`render` 里也调一次，
                    // 这样即使这条循环哪天又挂了，只要有一次重绘图标也能补上。
                    let got_background = panel.collect_background();
                    let now_pending = panel.app.pending;
                    let has_loading = panel
                        .app
                        .items
                        .iter()
                        .any(|item| matches!(item.control, crate::providers::Control::Loading));
                    let hold_expired = panel.holding_resize
                        && panel
                            .pending_since
                            .is_some_and(|at| at.elapsed() >= Duration::from_millis(80));
                    if got_events || got_background || was_pending != now_pending || hold_expired {
                        cx.notify();
                    }
                    now_pending || has_loading
                }) {
                    Ok(next) => pending = next,
                    Err(_) => {
                        // 窗口 / view 的弱引用失效（开机时 DPI 变化重建窗口就会碰到）：
                        // 退出后由 `render` 里的 `ensure_poll` 重起一条。
                        debug_log("poll: window context 失效，退出");
                        break;
                    }
                }
            }
            alive.store(false, std::sync::atomic::Ordering::Release);
            debug_log("poll: exit");
        })
        .detach();
    }

    /// 收后台送回来的图标 / favicon / Steam 封面（**失败也记下来**，别每帧重试）。
    ///
    /// 返回「有没有新东西」：轮询循环据此决定要不要 `notify`；`render` 里也调一次
    /// （不 notify），这样即使那条循环哪天又挂了，只要有一次重绘图标也能补上。
    fn collect_background(&mut self) -> bool {
        let mut got = false;
        // 应用图标：worker 线程提取完送回来（失败也回一个 `None`）
        while let Ok((command, icon)) = self.icon_rx.try_recv() {
            self.icon_pending.remove(&command);
            // 先落缓存（**失败也存 `None`**）：否则下一帧 `prefetch_icons` 会重新排队。
            // Steam 项（本地无 exe）每次都会走 CDN 兜底，失败后再排队就是无限 spawn 线程
            // —— 2026-11-20 日志里同一条 `How to Fish` 反复 BEGIN/NONE。
            let failed = icon.is_none();
            self.icons.insert(command.clone(), icon);
            got = true;
            // 本地没图且是 Steam 游戏 → 交给已有的 CDN 通道再试一次
            // （回来会覆盖这里的 `None`；失败就永久留 `None`）
            if failed
                && steamicon::appid(&command).is_some()
                && !self.steam_pending.contains(&command)
            {
                self.steam_pending.insert(command.clone());
                let tx = self.steam_tx.clone();
                std::thread::spawn(move || {
                    let icon = steamicon::fetch(&command);
                    let _ = tx.send((command, icon));
                });
            }
        }
        // favicon：后台线程抓完就从 channel 收回来（拉不回来的不放进来，行上继续显示地球）
        while let Ok((host, icon)) = self.favicon_rx.try_recv() {
            self.favicon_pending.remove(&host);
            if let Some(icon) = icon {
                self.favicons.insert(host, icon);
                got = true;
            }
        }
        // Steam：后台拉的 CDN 封面回来了就替换掉「没有图标」的占位
        while let Ok((command, icon)) = self.steam_rx.try_recv() {
            self.steam_pending.remove(&command);
            if let Some(icon) = icon {
                self.icons.insert(command, Some(icon));
                got = true;
            }
        }
        got
    }

    /// 轮询循环的自愈：`start_poll` 起的那条退出后，只要还有一次重绘就重起一条。
    ///
    /// 节流 1 秒 —— 万一它是「起来就秒退」（窗口还处在重建中的那种状态），
    /// 不要每帧 spawn 一条新循环。
    fn ensure_poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .poll_alive
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let ready = self
            .poll_started_at
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if !ready {
            return;
        }
        self.poll_started_at = Some(std::time::Instant::now());
        let alive = self.poll_alive.clone();
        Self::start_poll(alive, window, cx);
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = keys::to_key(&event.keystroke);

        // 菜单开着时键盘归菜单：↑↓ 移高亮、Enter 执行、Esc 关闭；
        // 其它键关掉菜单后继续正常处理（不能连输入一起吞掉 —— 用户可能只是想接着打字）
        if let Some(menu) = self.menu {
            use crossterm::event::KeyCode as Kc;
            let count = self.app.menu_for(menu.row).len().max(1);
            if let Some(k) = key.as_ref() {
                match k.code {
                    Kc::Esc | Kc::Left => {
                        self.menu = None;
                        window.focus(&self.focus);
                        cx.notify();
                        return;
                    }
                    Kc::Up => {
                        self.menu = Some(MenuState {
                            selected: (menu.selected + count - 1) % count,
                            ..menu
                        });
                        cx.notify();
                        return;
                    }
                    Kc::Down => {
                        self.menu = Some(MenuState {
                            selected: (menu.selected + 1) % count,
                            ..menu
                        });
                        cx.notify();
                        return;
                    }
                    Kc::Enter => {
                        let entries = self.app.menu_for(menu.row);
                        self.menu = None;
                        if let Some((_, action)) = entries.get(menu.selected).cloned() {
                            let hide = self.app.run_menu(menu.row, action);
                            if hide {
                                self.app.should_hide = false;
                                self.hide(window);
                            }
                        }
                        cx.notify();
                        return;
                    }
                    _ => {}
                }
            }
            self.menu = None;
            cx.notify();
        }

        let question = matches!(
            key,
            Some(crossterm::event::KeyEvent {
                code: crossterm::event::KeyCode::Char('?'),
                ..
            })
        );

        // 帮助浮层：`?` 开关，其它任意键关掉（Esc 也关）
        if self.help {
            if !question {
                self.help = false;
            }
            self.text_block = Some(std::time::Instant::now() + Duration::from_millis(50));
            window.focus(&self.focus);
            cx.notify();
            return;
        }
        if question {
            self.help = true;
            self.text_block = Some(std::time::Instant::now() + Duration::from_millis(50));
            window.focus(&self.focus);
            cx.notify();
            return;
        }

        // 补全浮层：有候选时 ↑↓ 只移动高亮（不进列表模式），**回车落字**
        // （用户 2026-11-19：「刚打完 provider 要什么执行」）
        if !self.list_mode && self.app.completion.is_some() {
            use crossterm::event::KeyCode as Kc;
            if let Some(k) = key.as_ref() {
                let plain = k.modifiers.is_empty();
                match k.code {
                    Kc::Up if plain => {
                        self.app.cycle_completion(-1);
                        window.focus(&self.focus);
                        cx.notify();
                        return;
                    }
                    Kc::Down if plain => {
                        self.app.cycle_completion(1);
                        window.focus(&self.focus);
                        cx.notify();
                        return;
                    }
                    Kc::Enter if plain => {
                        let index = self
                            .app
                            .completion
                            .as_ref()
                            .and_then(|completion| completion.index)
                            .unwrap_or(0);
                        self.app.complete_to(index);
                        window.focus(&self.focus);
                        cx.notify();
                        return;
                    }
                    _ => {}
                }
            }
        }

        // 开屏紧凑态（只有输入行）按 Enter：**先展开列表**，不要直接执行第一项。
        // 空输入时用户根本没选，回车就打开某个收藏/历史太容易误触（2026-11-19 反馈）。
        // 展开后再按 Enter 才执行；↓ 仍是「展开 + 到第二项」。
        if self.app.input.is_empty()
            && !self.hint_open
            && matches!(&key, Some(k) if k.code == crossterm::event::KeyCode::Enter && k.modifiers.is_empty())
        {
            self.list_mode = true;
            self.hint_open = true;
            window.focus(&self.focus);
            cx.notify();
            return;
        }

        // 紧凑态（或任意输入模式）按 ↓：**进列表模式**，并把开屏列表拉下来。
        // 不移动选择 —— 进模式后 ↓ 才管移动（用户 2026-11-19：列表与输入区要分开）。
        let plain_down = matches!(
            &key,
            Some(k) if k.code == crossterm::event::KeyCode::Down && k.modifiers.is_empty()
        );
        // 输入历史模式：↑ 更早、↓ 更新（翻到底自动回草稿并退出）。
        // 这一层必须在 ↓ 进列表之前判 —— 否则历史里按 ↓ 会直接跳到列表模式（2026-11-19 反馈）。
        if !self.list_mode && self.app.in_history() {
            use crossterm::event::KeyCode as Kc;
            if let Some(k) = key.as_ref() {
                match k.code {
                    Kc::Up => {
                        self.app.history_prev();
                        self.cursor_on = true;
                        self.blink_at = std::time::Instant::now() + Duration::from_millis(500);
                        window.focus(&self.focus);
                        cx.notify();
                        return;
                    }
                    Kc::Down => {
                        self.app.history_next();
                        self.cursor_on = true;
                        self.blink_at = std::time::Instant::now() + Duration::from_millis(500);
                        window.focus(&self.focus);
                        cx.notify();
                        return;
                    }
                    _ => {}
                }
            }
        }

        // 输入模式 ↓：进列表模式，并**直接选中下一项**（回车执行第 1 项，↓ 就该到第 2 项）。
        // 已经在列表模式里，↓ 归下面的导航分支。
        if plain_down && !self.list_mode {
            self.list_mode = true;
            self.hint_open = true;
            self.app.on_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Down,
                crossterm::event::KeyModifiers::NONE,
            ));
            window.focus(&self.focus);
            cx.notify();
            return;
        }

        // 列表模式：输入框失焦，键只作用于列表。空格才能当菜单键（输入模式下空格是分隔符）
        if self.list_mode {
            let Some(k) = key else {
                return;
            };
            use crossterm::event::KeyCode as Kc;
            if k.code == Kc::Esc {
                self.list_mode = false;
                self.menu = None;
                // 回到输入框：光标重新亮起并开始闪
                self.cursor_on = true;
                self.blink_at = std::time::Instant::now() + Duration::from_millis(500);
                window.focus(&self.focus);
                cx.notify();
                return;
            }
            if k.code == Kc::Char(' ') && k.modifiers.is_empty() {
                let index = self.app.list_state.selected().unwrap_or(0);
                if !self.open_menu_for_row(index) {
                    self.app.status = Some((i18n::menu_empty().to_string(), true));
                }
                window.focus(&self.focus);
                cx.notify();
                return;
            }
            // → 开菜单、← 关菜单（输入模式下这两个是光标移动，不能抢）
            if k.code == Kc::Right {
                let index = self.app.list_state.selected().unwrap_or(0);
                if !self.open_menu_for_row(index) {
                    self.app.status = Some((i18n::menu_empty().to_string(), true));
                }
                window.focus(&self.focus);
                cx.notify();
                return;
            }
            if k.code == Kc::Left {
                self.menu = None;
                window.focus(&self.focus);
                cx.notify();
                return;
            }
            // Home / End：到列表首尾（`App::select_first` / `select_last`）
            if k.code == Kc::Home {
                self.app.select_first();
                window.focus(&self.focus);
                cx.notify();
                return;
            }
            if k.code == Kc::End {
                self.app.select_last();
                window.focus(&self.focus);
                cx.notify();
                return;
            }
            // 退格 / Delete 是**编辑键**：不产生字符，`replace_text_in_range` 收不到，
            // 只能在这里放行。语义和字符键一致 —— 列表模式按退格 = 回输入框再删一个字
            // （用户 2026-11-20：在列表里按几下 backspace 完全没反应，看着像面板卡住）。
            if matches!(k.code, Kc::Backspace | Kc::Delete) {
                self.leave_list_mode();
            } else if !matches!(
                // 其余只放行导航 / 执行类键；字符键由 IME handler 自动回输入框
                k.code,
                Kc::Up
                    | Kc::Down
                    | Kc::PageUp
                    | Kc::PageDown
                    | Kc::Tab
                    | Kc::BackTab
                    | Kc::Enter
                    | Kc::Char('1'..='9')
            ) {
                return;
            }
        }

        // 输入模式 ↑：**翻输入历史**（终端语义），不进列表、不动选择。
        // 列表模式里的 ↑ 仍是「向上移一项」（走下面的导航分支）。
        if !self.list_mode
            && matches!(&key, Some(k) if k.code == crossterm::event::KeyCode::Up && k.modifiers.is_empty())
        {
            self.app.history_prev();
            // 翻历史会改输入内容：光标重新亮起并开始闪
            self.cursor_on = true;
            self.blink_at = std::time::Instant::now() + Duration::from_millis(500);
            window.focus(&self.focus);
            cx.notify();
            return;
        }

        let is_escape = matches!(
            &key,
            Some(k) if k.code == crossterm::event::KeyCode::Esc
        );

        // Esc 逐层退的第一层：正在翻输入历史就退出历史模式（不清输入、不收紧凑）
        if is_escape && self.app.in_history() {
            self.app.leave_history();
            window.focus(&self.focus);
            cx.notify();
            return;
        }

        // 展开着的时候，Esc 先收回紧凑形态，而不是直接隐藏面板
        // 收紧凑只管「开屏展开着」的情况（输入为空）。输入非空时 Esc 的语义是**清空输入**，
        // 不能被这一层吃掉 —— 否则 `@app` → ↓ → Esc → Esc 要按两次才清空（2026-11-19 反馈）。
        if is_escape && self.hint_open && self.app.input.is_empty() {
            self.hint_open = false;
            window.focus(&self.focus);
            cx.notify();
            return;
        }

        let before = (self.app.input.len(), self.app.cursor);
        if let Some(key) = key {
            // 普通字符由 IME / input handler 通过 `replace_text_in_range` 送进来，
            // 这里再 insert 一次就成双份了。只有选择模式的 1–9 要自己处理。
            let select_digit = self.app.select_mode
                && matches!(
                    key.code,
                    crossterm::event::KeyCode::Char('1'..='9')
                );
            let plain_text = matches!(key.code, crossterm::event::KeyCode::Char(_))
                && !key
                    .modifiers
                    .intersects(crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::ALT);
            if !plain_text || select_digit {
                self.app.on_key(key);
            }
        }

        if self.app.should_hide {
            self.app.should_hide = false;
            self.hide(window);
            return;
        }
        if self.app.should_quit {
            cx.quit();
            return;
        }

        // 光标动了（←→ / Home / End / 打字）就让它先亮着，再重新开始闪
        if (self.app.input.len(), self.app.cursor) != before {
            self.cursor_on = true;
            self.blink_at = std::time::Instant::now() + Duration::from_millis(500);
            // 清空输入 = 回到刚呼出的紧凑形态
            if self.app.input.is_empty() {
                self.hint_open = false;
            }
        }

        // 选框/滚动立即起步：`animate()` 平时在后台轮询里跑（空闲时 120ms 一轮），
        // 按键后干等那一轮会明显「迟钝」。这里先把目标算好、立刻推一帧。
        if let Some(index) = self.app.list_state.selected() {
            self.aim_marker(index as f32 * self.row_height());
        }
        self.animate();

        // 焦点别丢（Esc 清空输入、点列表之后都要能继续打字）
        window.focus(&self.focus);
        cx.notify();
    }

    /// 帮助浮层期间（以及刚切隐的那一下）不要往输入框插字
    fn text_blocked(&self) -> bool {
        self.help
            || self
                .text_block
                .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// 设选框目标。目标没变就什么都不做（每帧重置起点会让动画永远走不完）。
    /// 位移超过一屏时直接瞬移（循环回第一条时选框不该扫过整屏）。
    fn aim_marker(&mut self, target: f32) {
        if (target - self.marker_target).abs() < 0.5 {
            return;
        }
        let distance = (target - self.marker_y).abs();
        self.marker_from = self.marker_y;
        self.marker_start = std::time::Instant::now();
        self.marker_target = target;
        if distance > self.scroll_viewport.max(1.0) {
            self.marker_y = target;
            self.marker_from = target;
        }
    }

    /// 设滚动目标（变化时才记起点，并把起点时刻对齐到选框的，保证两者同步）
    fn aim_scroll(&mut self, target: f32) {
        let target = target.clamp(0.0, self.scroll_max);
        if (target - self.scroll_target).abs() < 0.5 {
            return;
        }
        let distance = (target - self.scroll_y).abs();
        self.scroll_from = self.scroll_y;
        // 与选框同一个起始时刻：滚动目标比选框晚一帧算出，用选框的时刻才能追上进度
        self.scroll_start = self.marker_start;
        self.scroll_target = target;
        if distance > self.scroll_viewport.max(1.0) {
            self.scroll_y = target;
            self.scroll_from = target;
        }
    }

    /// 双击列表项 = 按回车（执行当前项）
    fn run_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.app.on_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        if self.app.should_hide {
            self.app.should_hide = false;
            self.hide(window);
        }
        if self.app.should_quit {
            cx.quit();
        }
    }

    /// 隐藏面板，并把这次会话的输入 / 浮层 / 动画位置清干净。
    ///
    /// TUI 的 `main.rs` 一直是 `app.reset()` + `hide_panel`，GUI 少了 `reset()` ——
    /// 表现就是「执行完再唤起，输入框里还是上次那行字」（2026-11-19 用户反馈）。
    /// 托盘 / 热键的 `ShowWindow` 不经过 `Panel`，所以只能在隐藏侧清。
    fn hide(&mut self, window: &mut Window) {
        self.app.reset();
        self.hint_open = false;
        self.list_mode = false;
        self.menu = None;
        self.was_empty = self.app.input.is_empty();
        self.help = false;
        self.text_block = None;
        self.cursor_on = true;
        self.pending_since = None;
        self.holding_resize = false;
        // 动画位置也归零：下次唤起从列表顶部起步，选框不会残留在上一次的位置
        self.marker_y = 0.0;
        self.marker_from = 0.0;
        self.marker_target = 0.0;
        self.scroll_y = 0.0;
        self.scroll_from = 0.0;
        self.scroll_target = 0.0;
        let compact_h = self.compact_height();
        if (f32::from(window.bounds().size.height) - compact_h).abs() > 1.0 {
            self.pending_resize = Some(compact_h);
            window.resize(size(window.bounds().size.width, px(compact_h)));
        }
        #[cfg(windows)]
        crate::util::hide_panel(PanelKind::Gui);
    }

    /// 输入行：`❯ ` + 输入内容 + 光标（Step 3 换成真光标 + 水平滚动）
    fn input_row(&mut self, window: &Window, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        // 光标按 `app.cursor` 拆开，前后各画一段
        let at = self
            .app
            .input
            .char_indices()
            .nth(self.app.cursor)
            .map(|(index, _)| index)
            .unwrap_or(self.app.input.len());
        let (before, _after) = self.app.input.split_at(at);
        // 已激活的命令前缀（`@pi `）→ 原子 chip：字形 + 关键字。
        // chip 盖住 `input[..chip_end]`，但只显示「去掉前缀符」的部分（`@pi` → `pi`）——
        // `@` 的语义已经由 chip 这个形状承担，再写进去只是占位。
        // chip 只是渲染：光标 / 选区一旦落进关键字范围，就**降级成普通文字**重画。
        // 不降级的话光标在胶囊内部没地方放（旧代码把光标画在胶囊末尾），
        // 表现就是 `@app` 按 Home 后光标「跳到胶囊后面」（2026-11-19 反馈）。
        let chip = self
            .app
            .chip_end
            .filter(|end| {
                self.app.cursor >= *end && self.app.anchor.is_none_or(|anchor| anchor >= *end)
            })
            .map(|end| {
                let label: String = self.app.input.chars().skip(1).take(end - 1).collect();
                let keyword = self.app.chip_keyword().unwrap_or_default().to_string();
                (end, label, glyphs::for_keyword(&keyword))
            });
        let chip_end = chip.as_ref().map(|(end, _, _)| *end);
        // 光标的目标位置：提示符 + chip（若已激活）+ 已输入 + 预编辑（全部按真实字形宽度量）
        let preedit = self.preedit.as_ref().map(|(_, text)| text.clone());
        let prompt_width = text_width(window, style::PROMPT, style::INPUT_SIZE);
        let chip_width = chip
            .as_ref()
            .map(|(_, label, glyph)| {
                text_width(window, &glyph.to_string(), style::CHIP_INPUT_SIZE)
                    + style::CHIP_INPUT_INNER_GAP
                    + text_width(window, label, style::CHIP_INPUT_SIZE)
                    + style::CHIP_INPUT_PAD_X * 2.0
                    + style::CHIP_INPUT_GAP
            })
            .unwrap_or(0.0);
        // chip 盖住的那段文字不再按字符宽度算（它已经被画成胶囊了）
        let before_width = match chip_end {
            // 走到这里光标一定在块之后（进块时 chip 已降级为 None，见上面）
            Some(end) => {
                let rest: String = before.chars().skip(end).collect();
                chip_width + text_width(window, &rest, style::INPUT_SIZE)
            }
            None => text_width(window, before, style::INPUT_SIZE),
        };
        let preedit_width = preedit
            .as_ref()
            .map(|text| text_width(window, text, style::INPUT_SIZE))
            .unwrap_or(0.0);
        self.caret_target = prompt_width + before_width + preedit_width;

        // 光标高度 = 文本行高（ascent + descent），上下边界与字形一致
        {
            let text_system = window.text_system();
            let font_id = text_system.resolve_font(&gpui::font(style::FONT));
            let size = px(style::INPUT_SIZE);
            let ascent = f32::from(text_system.ascent(font_id, size));
            // 注意：GPUI 的 `descent()` 返回**负值**（形如 -4.5），行高是 ascent - descent
            let descent = f32::from(text_system.descent(font_id, size));
            let line_height = ascent - descent;
            if line_height > 0.0 {
                self.caret_height = line_height;
                self.caret_top = (style::INPUT_HEIGHT - self.caret_height) / 2.0;
                {
                    // 只在几何变化时记一行（对比紧凑态 / 展开态）
                    if (self.caret_height - line_height).abs() > 0.05
                        || (self.caret_top - (style::INPUT_HEIGHT - line_height) / 2.0).abs() > 0.05
                    {
                        debug_log(&format!(
                            "caret 变化: h {:.1} -> {:.1}, top {:.1} -> {:.1} (line={:.1})",
                            self.caret_height,
                            line_height,
                            self.caret_top,
                            (style::INPUT_HEIGHT - line_height) / 2.0,
                            line_height
                        ));
                    }
                }
            }
        }

        let mut row = div()
            .relative()
            .h(px(style::INPUT_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .overflow_hidden()
            // 点输入行 = 把焦点收回输入框（用户 2026-11-19：鼠标点哪边焦点在哪边）
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|panel: &mut Panel, _: &gpui::MouseDownEvent, window, cx| {
                    panel.leave_list_mode();
                    panel.cursor_on = true;
                    panel.blink_at = std::time::Instant::now() + Duration::from_millis(500);
                    window.focus(&panel.focus);
                    cx.notify();
                }),
            )
            .child(
                // 文本输入 / IME 的注册点：`handle_input` 只能在 paint 阶段调用。
                // 用 1×1 的绝对定位块贴在行首——0×0 的元素不会 paint，handler 就注册不上。
                gpui::canvas(
                    |bounds, _window, _cx| bounds,
                    {
                        let focus = self.focus.clone();
                        let entity = cx.entity();
                        move |bounds, _prepainted, window, cx| {
                            register_input_handler(bounds, &focus, entity.clone(), window, cx);
                        }
                    },
                )
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .w(px(1.))
                .h(px(1.)),
            );

        // 提示符：列表模式（输入框失焦）或**整个窗口失去系统焦点**时都变暗
        let input_dimmed = self.list_mode || !window.is_window_active();
        row = row.child(
            div()
                .text_size(px(style::INPUT_SIZE))
                .text_color(if input_dimmed { p.faint } else { p.accent })
                .child(style::PROMPT),
        );

        // 已激活的 provider chip：胶囊底 + 类型字形 + 关键字（选中时底色亮一档）
        if let Some((_, label, glyph)) = &chip {
            let selected = self
                .app
                .selection()
                .is_some_and(|(start, _)| start < chip_end.unwrap_or(0));
            let tint = if selected { 0.42 } else { 0.2 };
            row = row.child(
                div()
                    .h(px(style::CHIP_INPUT_HEIGHT))
                    .flex_shrink_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(style::CHIP_INPUT_INNER_GAP))
                    .px(px(style::CHIP_INPUT_PAD_X))
                    .mr(px(style::CHIP_INPUT_GAP))
                    .rounded(px(style::CHIP_INPUT_RADIUS))
                    .bg(style::mix(p.panel, p.accent, tint))
                    .child(
                        div()
                            .text_size(px(style::CHIP_INPUT_SIZE))
                            .text_color(p.accent)
                            .child(glyph.to_string()),
                    )
                    .child(
                        div()
                            .text_size(px(style::CHIP_INPUT_SIZE))
                            .text_color(p.fg)
                            .child(label.clone()),
                    ),
            );
        }

        // 输入行按「选区边界」切成假设干段：普通段不着色，选中段给一层 `overlay` 底色。
        // 光标可能落在选区中间（Shift+← 往左就一直如此），所以前后两半都要按 cursor 再切一次。
        //
        // 光标之前：普通 → 选中 → 普通
        {
            let chars: Vec<char> = self.app.input.chars().collect();
            let n = chars.len();
            let c = self.app.cursor.min(n);
            let (sel_start, sel_end) = self.app.selection().unwrap_or((c, c));
            let cut = |a: usize, b: usize| -> String {
                let a = a.min(n);
                let b = b.min(n).max(a);
                chars[a..b].iter().collect()
            };
            let mut parts: Vec<(String, bool)> = Vec::new();

            // chip 盖住的前缀不再当普通文字重画（它已经是胶囊），切段从 chip 之后开始
            let start = chip_end.unwrap_or(0);
            let before_sel = sel_start.min(c).max(start);
            if before_sel > start {
                parts.push((cut(start, before_sel), false));
            }
            let before_sel_end = sel_end.min(c).max(before_sel);
            if before_sel_end > before_sel {
                parts.push((cut(before_sel, before_sel_end), true));
            }
            if c > before_sel_end {
                parts.push((cut(before_sel_end, c), false));
            }

            for (text, selected) in parts {
                if text.is_empty() {
                    continue;
                }
                let mut segment = div()
                    .text_size(px(style::INPUT_SIZE))
                    .text_color(p.fg)
                    .child(text);
                if selected {
                    segment = segment.bg(p.overlay);
                }
                row = row.child(segment);
            }
        }

        // 输入法预编辑（拼音还没上屏）：画在光标处、带底色
        if let Some(text) = preedit {
            row = row.child(
                div()
                    .px(px(1.))
                    .rounded(px(2.))
                    .bg(p.panel)
                    .text_size(px(style::INPUT_SIZE))
                    .text_color(p.fg)
                    .child(text),
            );
        }

        // 光标之后：普通 → 选中 → 普通（同样的切法，起点是 `cursor`）
        {
            let chars: Vec<char> = self.app.input.chars().collect();
            let n = chars.len();
            let c = self.app.cursor.min(n);
            let (sel_start, sel_end) = self.app.selection().unwrap_or((c, c));
            let cut = |a: usize, b: usize| -> String {
                let a = a.min(n);
                let b = b.min(n).max(a);
                chars[a..b].iter().collect()
            };
            let mut parts: Vec<(String, bool)> = Vec::new();

            // 光标之后也不重画 chip 那一段（防御：`c` 理论上已 >= chip 末尾）
            let after_sel = sel_start.max(c).max(chip_end.unwrap_or(0));
            if after_sel > c {
                parts.push((cut(c, after_sel), false));
            }
            let after_sel_end = sel_end.max(c);
            if after_sel_end > after_sel {
                parts.push((cut(after_sel, after_sel_end), true));
            }
            if n > after_sel_end {
                parts.push((cut(after_sel_end, n), false));
            }

            for (text, selected) in parts {
                if text.is_empty() {
                    continue;
                }
                let mut segment = div()
                    .text_size(px(style::INPUT_SIZE))
                    .text_color(p.fg)
                    .child(text);
                if selected {
                    segment = segment.bg(p.overlay);
                }
                row = row.child(segment);
            }
        }
        row
        // 光标：绝对定位（位置由动画插值驱动，所以不能占布局）。
        // 高度与位置按字体的 ascent/descent 算 —— GPUI 的文本在容器里是 `items_center`，
        // 字形上边界就是 (行高 - (ascent+descent)) / 2，和这里完全一致。
        .child(
            div()
                .absolute()
                .left(px(self.caret_x))
                .top(px(self.caret_top))
                .w(px(style::CURSOR_WIDTH))
                .h(px(self.caret_height))
                .bg(if self.cursor_on { p.accent } else { p.background }),
        )
        .into_any_element()
    }

    fn separator(&self, p: Palette) -> AnyElement {
        div()
            .h(px(1.))
            .w_full()
            .flex_shrink_0()
            .bg(p.border)
            .into_any_element()
    }

    /// 输入框下面那块：紧凑模式下空输入时整块隐藏（只留一条输入行）
    fn body(&mut self, window: &Window, cx: &mut Context<Self>, p: Palette) -> AnyElement {
        if !self.help && self.compact() {
            return div().flex_1().into_any_element();
        }
        self.list_area(window, cx, p)
    }

    /// 键盘打开菜单（空格）：位置对齐那一行，不用鼠标坐标。
    ///
    /// 返回 `false` = 这行没有可做的菜单项（调用方给提示，别静默没反应）。
    /// 列表模式下收到字符输入：切回输入框（用户 2026-11-19：打字就回输入）。
    ///
    /// 调用方是 IME 的两个 handler —— 它们本来在列表模式下直接丢弃字符，
    /// 现在改成先回输入模式再插入，避免「怎么打不上字」。
    fn leave_list_mode(&mut self) {
        if !self.list_mode {
            return;
        }
        self.list_mode = false;
        self.cursor_on = true;
        self.blink_at = std::time::Instant::now() + Duration::from_millis(500);
    }

    fn open_menu_for_row(&mut self, index: usize) -> bool {
        if self.app.menu_for(index).is_empty() {
            return false;
        }
        let row_h = self.row_height();
        let first = if row_h > 0.0 {
            (self.scroll_y / row_h).round().max(0.0) as usize
        } else {
            0
        };
        let y = style::PADDING
            + style::INPUT_HEIGHT
            + 1.0
            + style::LIST_TOP
            + index.saturating_sub(first) as f32 * row_h;
        let x = style::PADDING + style::BADGE_WIDTH + 24.0;
        self.menu = Some(MenuState {
            row: index,
            x,
            y,
            selected: 0,
        });
        true
    }

    /// 鼠标滚轮 = 上下移动选中项（和 ↑↓ 等价）
    fn on_scroll(&mut self, event: &ScrollWheelEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 滚轮 = 走开：菜单留在原地会挡着新滚到的行
        if self.menu.take().is_some() {
            cx.notify();
        }
        let lines = match event.delta {
            // 精确像素（触控板）：按行高折算，刻度小的地方会累积到一整行才动
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / 24.0,
            ScrollDelta::Lines(delta) => delta.y,
        };
        // **一格滚轮只走一行**：系统默认一次滚 3 行，启动器里一跳三条太快了
        // （用户反馈「往上滚感觉滚多了」）。不足一行的部分累积起来，触控板也能用。
        self.wheel_accum += lines;
        let whole = self.wheel_accum.trunc();
        self.wheel_accum -= whole;
        let steps = (whole as i32).clamp(-1, 1);
        debug_log(&format!(
            "wheel: delta={:?} lines={lines:.2} steps={steps}",
            event.delta
        ));
        if steps == 0 {
            return;
        }
        // 向下滚 = 往下选（Windows 的滚动方向在 GPUI 里已经是「内容滚动量」，
        // 正值表示内容向上走，所以这里取反）
        let code = if steps > 0 {
            crossterm::event::KeyCode::Up
        } else {
            crossterm::event::KeyCode::Down
        };
        for _ in 0..steps.unsigned_abs() {
            self.app.on_key(crossterm::event::KeyEvent::new(
                code,
                crossterm::event::KeyModifiers::NONE,
            ));
        }
        if let Some(index) = self.app.list_state.selected() {
            self.aim_marker(index as f32 * self.row_height());
        }
        self.animate();
        window.focus(&self.focus);
        cx.notify();
    }

    /// 每帧推进动画：垂直滚动、选框滑动、光标滑动。
    ///
    /// 返回「是否还在动」——调用方据此决定要不要按 60fps 继续重绘。
    /// `[gui] animations = false` 时全部瞬移（不做插值）。
    fn animate(&mut self) -> bool {
        if !self.animations {
            self.scroll_y = self.scroll_target;
            self.marker_y = self.marker_target;
            self.caret_x = self.caret_target;
            self.marker_moving = false;
            self.chip_settled_at = std::time::Instant::now() - Duration::from_secs(5);
            return false;
        }

        let mut moving = false;

        // 选框与列表滚动共用「固定时长 ease-out」：进度一致 → 内容看着是跟着选框走的。
        // （以前两者各自指数逼近，120Hz 下两三帧就冲完，而且容易一快一慢）
        let t = (self.marker_start.elapsed().as_secs_f32() / style::MOVE_SECS).min(1.0);
        let ease = 1.0 - (1.0 - t) * (1.0 - t);
        let was_moving = self.marker_moving;
        if t < 1.0 {
            self.marker_y = self.marker_from + (self.marker_target - self.marker_from) * ease;
            self.marker_moving = true;
            moving = true;
        } else {
            self.marker_y = self.marker_target;
            self.marker_moving = false;
        }

        // 滚动用自己的进度（起点时刻对齐选框的，算目标比选框晚一帧）
        let st = (self.scroll_start.elapsed().as_secs_f32() / style::MOVE_SECS).min(1.0);
        let sease = 1.0 - (1.0 - st) * (1.0 - st);
        if st < 1.0 {
            self.scroll_y = self.scroll_from + (self.scroll_target - self.scroll_from) * sease;
            moving = true;
        } else {
            self.scroll_y = self.scroll_target;
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.scroll_max);

        // 光标仍用指数插值（独立元件，跟手优先）
        let diff = self.caret_target - self.caret_x;
        if diff.abs() > style::SCROLL_SNAP {
            self.caret_x += diff * style::MOVE_EASE;
            moving = true;
        } else if self.caret_x != self.caret_target {
            self.caret_x = self.caret_target;
        }
        // 选框刚落地：记时刻（新 chip 从这里开始渐变成彩色），并多画一帧推进渐变
        if was_moving != self.marker_moving {
            if !self.marker_moving {
                self.chip_settled_at = std::time::Instant::now();
            }
            moving = true;
        }

        // detail 模式才走独立的时间渐变
        if self.marker_moving
            || (self.app.detail
                && self.chip_from.is_some()
                && self.chip_fade_start.elapsed().as_secs_f32() < style::CHIP_FADE_SECS)
        {
            moving = true;
        }

        moving
    }

    /// chip 的点亮进度：新选中行落地后 0 → 1 渐入，旧选中行在滑动开始时 1 → 0 渐出。
    fn chip_progress(&self, index: usize, selected: Option<usize>) -> f32 {
        {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            if N.fetch_add(1, Ordering::Relaxed) < 40
                && (selected == Some(index) || self.chip_from == Some(index))
            {
                debug_log(&format!(
                    "chip: idx={index} sel={selected:?} from={:?} moving={} y={:.1} -> {:.2}",
                    self.chip_from,
                    self.marker_moving,
                    self.marker_y,
                    self.chip_progress_raw(index, selected)
                ));
            }
        }
        self.chip_progress_raw(index, selected)
    }

    fn chip_progress_raw(&self, index: usize, selected: Option<usize>) -> f32 {
        if !self.animations {
            return f32::from(selected == Some(index));
        }
        // 卡片模式有物理滑动的选框（`marker_y`）：chip 的亮起进度直接绑定选框位置
        // 落在哪一行（覆盖度 `1 - |marker_y - row_y| / row_h`）。
        // 这样不管单步移动还是按住 ↑↓ 连滚，亮起的永远是选框此刻真正压住的那一行，
        // 选框追赶途中不会把前面目标行的 chip 提前点亮，也不会落下「两个亮着」或
        // 「刚压上去却先熄灭」的割裂感。
        if !self.app.detail {
            let row_h = self.row_height().max(1.0);
            let row_y = index as f32 * row_h;
            let distance = (self.marker_y - row_y).abs();
            let overlap = (1.0 - distance / row_h).clamp(0.0, 1.0);
            if overlap > 0.0 || selected != Some(index) {
                return overlap;
            }
            // 选框正在跨越中间多行赶路时，只有「选框完全压到目标行」才亮起；
            // 若目标距选框很远，目标行保持熄灭等待选框滑到（overlap=0）。
            return 0.0;
        }
        // detail 模式没有滑动选框，沿用按时间渐入/渐隐
        let fade = style::CHIP_FADE_SECS;
        if selected == Some(index) {
            (self.chip_fade_start.elapsed().as_secs_f32() / fade).clamp(0.0, 1.0)
        } else if self.chip_from == Some(index) {
            1.0 - (self.chip_fade_start.elapsed().as_secs_f32() / fade).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// 还有动画在跑吗（决定要不要注册下一帧回调）
    fn animating(&self) -> bool {
        if !self.animations {
            return false;
        }
        self.marker_moving
            || (self.scroll_target - self.scroll_y).abs() > style::SCROLL_SNAP
            || (self.caret_target - self.caret_x).abs() > style::SCROLL_SNAP
            || (self.app.detail && self.chip_fade_start.elapsed().as_secs_f32() < style::CHIP_FADE_SECS)
            || self.reveal_started.elapsed().as_secs_f32() < style::REVEAL_SECS
            || self.needs_scroll_raw()
    }

    /// 注册下一帧：推进动画 + 重绘，链条一直到动画结束
    fn schedule_animation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.animating() {
            return;
        }
        let entity = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = entity.update(cx, |panel, cx| {
                panel.animate();
                cx.notify();
            });
        });
    }

    /// 当前模式最多显示多少条。
    ///
    /// 不再写死：卡片两行一条、单行密度一行一条，条数必须和「窗口高度上限」对得上，
    /// 否则 `desired_height()` 算出的窗口装不下这么多行 → 最后一行被窗口底边裁掉。
    /// 所以这里按 `max_height` 反算能放几条，再拿常量当上限（大屏 / 小屏都不会跑偏）。
    fn max_visible_rows(&self) -> usize {
        let cap = if self.app.detail {
            style::MAX_VISIBLE_ROWS
        } else {
            style::CARD_VISIBLE_ROWS
        };
        // 与 `desired_height()` 里的 `base` / `LIST_TOP` / `STATUS_HEIGHT` 保持一致
        let chrome = style::PADDING * 2.0
            + style::BORDER * 2.0
            + style::INPUT_HEIGHT
            + 1.0
            + style::LIST_TOP * 2.0
            + style::STATUS_HEIGHT;
        let row_h = self.row_height();
        if row_h <= 0.0 {
            return cap;
        }
        let fits = ((self.max_height - chrome) / row_h).floor().max(1.0) as usize;
        fits.min(cap)
    }

    /// 提前提取「可视区附近」那些行的应用图标。
    ///
    /// 只跑 首行-2 .. 首行+可视条数+2 这一段（首屏 ~15 个），滚动时新出现的行
    /// 下一帧补上，已缓存的直接命中。**失败也缓存**，裸命令不会每帧重试。
    /// 网页行的图标：favicon 到位就给位图，否则（或 `web_icons = "globe"`）给地球。
    fn web_icon(&self, url: &str) -> RowIcon {
        if self.web_favicon
            && let Some(site) = favicon::Site::from_url(url)
            && let Some(icon) = self.favicons.get(&site.key)
        {
            return RowIcon::Image(icon.clone());
        }
        RowIcon::Glyph(glyphs::GLOBE)
    }

    /// 这一行的类型列画什么。
    ///
    /// 优先级：应用的位图 / 网页的 favicon > [`Self::glyph_for`] 算出的字形 > 没有（回落 chip）。
    fn row_icon(&self, item: &Item) -> RowIcon {
        // 1) 应用位图：`.lnk` / `.exe` 解析到的图标
        if let Action::Launch { command, .. } = &item.action
            && let Some(icon) = self.icons.get(command).cloned().flatten()
        {
            return RowIcon::Image(icon);
        }
        // 2) 网址：favicon 到位就用位图，否则（或 `web_icons = "globe"`）用地球
        if let Action::OpenUrl(url) = &item.action {
            return self.web_icon(url);
        }
        // 3) 其余靠字形
        Self::glyph_for(item).map_or(RowIcon::None, RowIcon::Glyph)
    }

    /// 除位图以外，这一行该用哪个字形（`None` = 没有，界面回落 chip）。
    ///
    /// 顺序：`Kind` 里比 `Action` 更具体的（pi 会话 / 老历史）> `Action` 分流。
    /// **不要按 `Kind::badge()` 再写一份平行表** —— badge 是文字、这里要形状，
    /// 两者口径不一样（`Switch` / `Setting` 的 badge 不同，图标只差 toggle / 齿轮）。
    fn glyph_for(item: &Item) -> Option<char> {
        // 老历史只有 `FillInput`，按 Action 会误判成命令列表的箭头
        if item.kind == Kind::History {
            return Some(glyphs::CLOCK);
        }
        match &item.action {
            // 目录走 `Open`、文件走 `Reveal`（go 的 Opener::Default）；按扩展名细分
            Action::Open(path) | Action::Reveal(path) => Some(glyphs::for_path(path)),
            Action::OpenInEditor { .. } => Some(glyphs::CODE),
            Action::LaunchInTerminal { .. } | Action::RunCommand { .. } => Some(glyphs::TERMINAL),
            Action::SetControl { .. } => Some(if item.kind == Kind::Switch {
                glyphs::TOGGLE
            } else {
                glyphs::COG
            }),
            Action::BlogAdmin { .. } | Action::BlogPreview { .. } => Some(glyphs::SERVER),
            Action::ServeStop { .. } | Action::ServeStopAll { .. } => Some(glyphs::STOP),
            Action::CreateBlogPost { .. } => Some(glyphs::PENCIL),
            // 命令列表（`:` 打出来的）给问号，其余 FillInput 给箭头
            Action::FillInput(_) => Some(if item.kind == Kind::Help {
                glyphs::QUESTION
            } else {
                glyphs::ARROW
            }),
            // 网址已在 `row_icon` 里处理；剩下的是没有图标的 `Launch`
            _ => None,
        }
    }

    fn prefetch_icons(&mut self) {
        if self.app.items.is_empty() {
            return;
        }
        let row_h = self.row_height().max(1.0);
        let first = (self.scroll_y / row_h).floor() as usize;
        let end = (first + self.max_visible_rows() + 2).min(self.app.items.len());
        for i in first.saturating_sub(2)..end {
            // 先 clone 出来，才能在不借用 `items` 的情况下改 `icons` / `favicons`
            let action = self.app.items[i].action.clone();
            let title = self.app.items[i].title().to_string();

            match action {
                Action::Launch { command, .. } => {
                    if self.icons.contains_key(&command) || self.icon_pending.contains(&command) {
                        continue;
                    }
                    // 提取交给 worker 线程（占位先用 chip / 字形）：这是首帧与打字卡顿的主因，
                    // 不能留在渲染线程上做。Steam 的 CDN 兜底等 worker 回来说「本地没图」再发。
                    self.icon_pending.insert(command.clone());
                    let custom = self.custom_icons.get(&command).cloned();
                    let _ = self.icon_task_tx.send((command, custom, title));
                }
                Action::OpenUrl(url) => {
                    if !self.web_favicon {
                        continue;
                    }
                    let Some(site) = favicon::Site::from_url(&url) else {
                        continue;
                    };
                    if self.favicons.contains_key(&site.key)
                        || self.favicon_pending.contains(&site.key)
                    {
                        continue;
                    }
                    self.favicon_pending.insert(site.key.clone());
                    let tx = self.favicon_tx.clone();
                    std::thread::spawn(move || {
                        let key = site.key.clone();
                        let icon = favicon::icon_for(&site);
                        let _ = tx.send((key, icon));
                    });
                }
                _ => {}
            }
        }
    }

    /// 当前列表的行高（含行间距）。
    ///
    /// - `detail = true`：单行对齐表（密度模式，`Ctrl+Tab`）
    /// - 默认：两行卡片（标题 + 次要信息）
    fn row_height(&self) -> f32 {
        if self.app.detail {
            style::ROW_HEIGHT + style::ROW_GAP
        } else {
            style::CARD_HEIGHT + style::ROW_GAP
        }
    }

    /// 选中的那行是不是宽到需要左右滚动（等宽字体估算，只读）
    fn needs_scroll_raw(&self) -> bool {
        if self.row_metrics.title <= 0.0 {
            return false;
        }
        let Some(index) = self.app.list_state.selected() else {
            return false;
        };
        let Some(item) = self.app.items.get(index) else {
            return false;
        };

        let row_advance = style::ROW_SIZE * 0.6;
        let note_advance = style::NOTE_SIZE * 0.6;

        // 标题列
        let title = item.columns.first().map(String::as_str).unwrap_or("");
        if display_width(title) as f32 * row_advance > self.row_metrics.title {
            return true;
        }

        // 其余列也要算：之前只看标题列，所以「标题不超宽、附注 / 第二行超宽」时
        // 压根不会推帧，滚动动画就停在第一帧（看着像「只播一次」）。
        if self.app.detail {
            let note = note_text(item);
            display_width(&note) as f32 * note_advance > self.row_metrics.note
        } else {
            let secondary = card_parts(item).0;
            display_width(&secondary) as f32 * note_advance > self.row_metrics.secondary
        }
    }

    /// 是否按「呼出只有输入框」的紧凑形态显示。
    ///
    /// 空输入 + 没有补全候选 + 没有手动按 ↓ 展开开屏列表。
    fn compact(&self) -> bool {
        self.app.input.is_empty() && self.app.completion.is_none() && !self.hint_open
    }

    /// 紧凑形态（只有输入行）的窗口高度
    fn compact_height(&self) -> f32 {
        style::PADDING * 2.0 + style::BORDER * 2.0 + style::INPUT_HEIGHT
    }

    /// 窗口应该多高：紧凑时只有输入行，展开时按结果行数算（条数见 `max_visible_rows()`）
    fn desired_height(&self) -> f32 {
        let base = self.compact_height() + 1.0;

        if self.compact() && !self.help {
            return base - 1.0; // 不画分隔线
        }

        if self.help {
            let rows = i18n::gui_help().len() as f32;
            return base + 24.0 + rows * 26.0 + style::STATUS_HEIGHT;
        }

        let visible = self.app.items.len().min(self.max_visible_rows()) as f32;
        let rows = visible.max(1.0);

        // 底部多留一截：滚到底时最后一行不贴着状态栏（看着像「没有底边」）
        base + style::LIST_TOP * 2.0 + rows * self.row_height() + style::STATUS_HEIGHT
    }

    /// 结果列表：`uniform_list` 虚拟化（`@hist` 200 条 / `@web` 上千条也不会全渲染）
    fn list_area(&mut self, window: &Window, cx: &mut Context<Self>, p: Palette) -> AnyElement {
        if self.app.items.is_empty() {
            let hint = if self.app.pending {
                i18n::loading().to_string()
            } else if self.app.loaded {
                self.app.empty_hint()
            } else {
                String::new()
            };
            return div()
                .flex_1()
                .w_full()
                .px(px(8.))
                .py(px(6.))
                .text_color(p.dim)
                .child(hint)
                .into_any_element();
        }

        // 列宽按真实窗口宽度算（等宽字体 + truncate 由 GPUI 按像素裁）
        let total = f32::from(window.bounds().size.width) - style::PADDING * 2.0;
        // 右侧尾巴列：密度模式只放控件状态；卡片模式还要放「次数 / 时间」。
        // 宽度按**实际内容**量（不能写死）：Clash 那行是「云上极速 · 3 小时前」，
        // 写死 72px 会把时间那半截裁掉，看着像「只显示了订阅名」。
        let card_mode = !self.app.detail;
        let trailing_width = {
            let widest = self
                .app
                .items
                .iter()
                .filter_map(|item| {
                    if item.control.is_control() {
                        Some(item.control.label())
                    } else if card_mode {
                        card_parts(item).1
                    } else {
                        None
                    }
                })
                .map(|text| display_width(&text))
                .max()
                .unwrap_or(0) as f32;
            if widest > 0.0 {
                (widest * style::NOTE_SIZE * 0.6 + 14.0).clamp(style::STATE_WIDTH, 260.0)
            } else {
                0.0
            }
        };
        let state_width = trailing_width;
        let number = if self.app.select_mode {
            style::NUMBER_WIDTH
        } else {
            0.0
        };
        let fixed = style::ACCENT_BAR
            + style::ROW_PAD_X * 2.0
            + style::ROW_GAP_X * 2.0
            + number
            + style::STAR_WIDTH
            + style::BADGE_WIDTH;
        // 密度模式：标题 + 拼接附注 + 状态；卡片模式：标题 + 右侧尾巴，第二行全宽
        let note_width = if card_mode {
            0.0
        } else {
            (total * 0.32)
                .clamp(80.0, 240.0)
                .min((total - fixed - state_width - 120.0).max(60.0))
        };
        let metrics = RowMetrics {
            title: (total - fixed - note_width - state_width).max(120.0),
            note: note_width,
            state: state_width,
            secondary: if card_mode {
                (total - fixed - style::ROW_PAD_X).max(80.0)
            } else {
                0.0
            },
        };
        self.row_metrics = metrics;

        let detail = self.app.detail;
        let row_h = self.row_height();

        // 先更新选框目标再拍 `snapshot`，这样同一帧里 `chip_progress` 能与选框位置完全对齐
        if let Some(index) = self.app.list_state.selected() {
            self.aim_marker(index as f32 * row_h);
        } else {
            self.aim_marker(0.0);
        }

        // 图标只对「可视区附近」的行提取（首屏 ~11 个），没 cache 的才走 COM + GDI；
        // 不能遍历全部条目 —— 74 个应用全解析一遍会让首屏明显迟滞。
        self.prefetch_icons();

        let rows = Arc::new(self.snapshot(metrics));
        let panel = cx.entity().downgrade();

        // 自己算「可视窗口 + 垂直偏移」，这样才能做平滑滚动
        // （GPUI 的 `uniform_list` 只能瞬间 scroll_to_item，没法插值）
        let visible_rows = rows.len().min(self.max_visible_rows());
        self.scroll_viewport = visible_rows as f32 * row_h;
        self.scroll_max = (rows.len() as f32 * row_h - self.scroll_viewport).max(0.0);

        // 选中项保持在可视区内，但**提前 `SCROLL_MARGIN_ROWS` 行**开始滚
        // （选框贴着窗口上/下边缘时看不清下一行，像「卡住了」）。
        //
        // 两个细节（都是「看着怪」的真因）：
        // 1. margin 只当**触发阈值**：目标是「刚好留出 margin」，再 clamp 到 `scroll_max`。
        //    以前把 margin 直接加在 `bottom - viewport` 上又不 clamp，触底就多滚一行空白
        // 2. **拿目标位置 `scroll_target` 判断**，不是动画中的 `scroll_y`：后者滞后，
        //    快速连按时会提前停住 / 向上滚时漏判，选框先跑出视口
        if let Some(index) = self.app.list_state.selected() {
            let top = index as f32 * row_h;
            let bottom = top + row_h;
            let margin = style::SCROLL_MARGIN_ROWS * row_h;
            let mut target = self.scroll_target;
            if top - margin < target {
                target = (top - margin).max(0.0);
            } else if bottom + margin > target + self.scroll_viewport {
                target = (bottom + margin - self.scroll_viewport).min(self.scroll_max);
            }
            self.aim_scroll(target);
        }
        self.scroll_target = self.scroll_target.clamp(0.0, self.scroll_max);
        self.scroll_y = self.scroll_y.clamp(0.0, self.scroll_max);

        // 只渲染可视区附近的行
        let first = ((self.scroll_y / row_h).floor() as usize).saturating_sub(1);
        let count = (self.scroll_viewport / row_h).ceil() as usize + 3;
        let last = (first + count).min(rows.len()).max(first);
        let mut inner = div()
            .absolute()
            // **必须减掉 `first * row_h`**：inner 里只堆 `first..last`，第一行落在
            // inner 的 y=0，而它在内容坐标系里的位置是 `first * row_h`。
            // 只写 `-scroll_y` 时偏差 = `first * row_h`，滚得越深偏得越多，
            // 到底部整片推到容器上方 → 列表一片空白（2026-11-18 修）。
            .top(px(first as f32 * row_h - self.scroll_y))
            .left(px(0.))
            .w_full()
            .flex()
            .flex_col();

        // 选框：一个独立的绝对定位块，位置由 `marker_y` 插值 —— 这样换行时是滑过去的。
        //
        // 注意坐标基准：inner 里只渲染 `first..last` 这几行，**第一行落在 y=0**，
        // 而 `marker_y` 是「整个列表的内容坐标」= index × row_h。滚动到下面（first > 0）时
        // 必须减掉 `first × row_h`，否则选框会一路往下漂（越按越偏）。
        if self.app.list_state.selected().is_some() {
            inner = inner.child(
                div()
                    .absolute()
                    // 行高 31 而卡片 28，卡片是居中的（上下各 ROW_GAP/2），marker 要跟着偏
                    .top(px(self.marker_y - first as f32 * row_h + style::ROW_GAP / 2.0))
                    .left(px(0.))
                    .w_full()
                    .h(px(row_h - style::ROW_GAP))
                    .rounded(px(style::ROW_RADIUS))
                    // 左侧绿条用边框画：不占内容宽度，列表能整体左移。
                    // **只有「窗口有系统焦点 + 键盘作用在列表上」才亮绿**，其余全灰
                    // （2026-11-19 用户要求）：绿条 = 「按键现在会作用到这一行」。
                    // 窗口被别的程序抢走焦点时，整窗都不该显示「我在响应」。
                    .border_l(px(style::ACCENT_BAR))
                    .border_color(if self.list_mode && window.is_window_active() {
                        p.accent
                    } else {
                        p.dim
                    })
                    .bg(p.row_selected),
            );
        }

        for row in &rows[first..last] {
            inner = inner.child(if detail {
                // 密度模式（`Ctrl+Tab`）：单行对齐表
                render_row(row, p, metrics, &panel)
            } else {
                render_card_row(row, p, metrics, &panel)
            });
        }

        let mut area = div()
            .id("list")
            .relative()
            .flex_1()
            .w_full()
            .overflow_hidden()
            .pb(px(style::LIST_TOP))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            // 点列表区（含空白）= 焦点给列表
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|panel: &mut Panel, _: &gpui::MouseDownEvent, window, cx| {
                    panel.list_mode = true;
                    panel.hint_open = true;
                    window.focus(&panel.focus);
                    cx.notify();
                }),
            )
            .child(inner);

        // 滚动条（只做指示，不能拖）：轨道铺满列表区右边，滑块高度 = 可视/内容。
        //
        // 用百分比（`relative`）而不是像素：列表区是 `flex_1`，高由窗口决定，
        // 而窗口高是固定的（主屏 55%），与「最多 12 行」的 `scroll_viewport` 不是一回事。
        // 算像素的话滑块只占顶部一小段，看着像没画满。
        // 轨道 = 上方空白 + 滑块，两者比例相加 ≤ 1，滚到底时正好贴底。
        let content_h = rows.len() as f32 * row_h;
        if content_h > self.scroll_viewport + 0.5 {
            let thumb = (self.scroll_viewport / content_h).clamp(style::SCROLLBAR_MIN_RATIO, 1.0);
            let fraction = if self.scroll_max > 0.0 {
                (self.scroll_y / self.scroll_max).clamp(0.0, 1.0)
            } else {
                0.0
            };
            area = area.child(
                div()
                    .absolute()
                    .right(px(1.))
                    .top(px(0.))
                    .bottom(px(0.))
                    .w(px(style::SCROLLBAR_WIDTH))
                    .child(div().h(relative(fraction * (1.0 - thumb))).w_full())
                    .child(
                        div()
                            .h(relative(thumb))
                            .w_full()
                            .rounded(px(style::SCROLLBAR_WIDTH / 2.0))
                            .bg(style::with_alpha(p.fg, style::SCROLLBAR_ALPHA)),
                    ),
            );
        }

        area.into_any_element()
    }

    /// 把当前结果快照成「一行一个结构体」，供 `uniform_list` 的闭包使用
    /// （闭包拿到的是 `&mut App`，碰不到 `self`）
    fn snapshot(&self, metrics: RowMetrics) -> Vec<RowSnapshot> {
        let selected = self.app.list_state.selected();
        let select_mode = self.app.select_mode;
        let advance = style::ROW_SIZE * 0.6;
        let note_advance = style::NOTE_SIZE * 0.6;
        let elapsed = self.scroll_started.elapsed().as_secs_f32();
        self.app
            .items
            .iter()
            .enumerate()
            .map(|(index, item)| RowSnapshot {
                index,
                columns: item.columns.clone(),
                badge: item.kind.badge(),
                icon: self.row_icon(item),
                selected: selected == Some(index),
                color: style::badge_color(item.kind),
                chip_progress: self.chip_progress(index, selected),
                favorite: self.app.is_favorite(item),
                unavailable: matches!(item.control, crate::providers::Control::Unavailable),
                number: (select_mode && index < 9).then_some(index + 1),
                state: item.control.is_control().then(|| {
                    (
                        item.control.label(),
                        control_color(&item.control, &self.palette),
                    )
                }),
                secondary: card_parts(item).0,
                trailing: card_parts(item).1,
                // 只有选中行会左右滚动（跟 TUI 一样），其余行裁掉就裁掉。
                // 用像素级 ping-pong + 时间基准，60fps 下是连续移动，不再是「一格一格跳」。
                shift: if selected == Some(index) {
                    let title = item.columns.first().map(String::as_str).unwrap_or("");
                    let overflow = display_width(title) as f32 * advance - metrics.title;
                    ping_pong(overflow, elapsed)
                } else {
                    0.0
                },
                note_shift: if selected == Some(index) {
                    // 密度模式滚拼接的附注；卡片模式滚第二行
                    let (text, width) = if self.app.detail {
                        (note_text(item), metrics.note)
                    } else {
                        (card_parts(item).0, metrics.secondary)
                    };
                    let overflow = display_width(&text) as f32 * note_advance - width;
                    ping_pong(overflow, elapsed)
                } else {
                    0.0
                },
                // detail 模式的每条明细列都单独算：超宽了就滚，没超就不动。
                // 之前这里只有「第一列 + 附注列」两路，detail 下除表头以外的列
                // 全走 `truncate()` 硬切，选中也看不到后半段。
            })
            .collect()
    }

    /// `?` 打开的键位说明（替换列表区）
    fn help_panel(&self, p: Palette) -> AnyElement {
        let mut list = div().w_full().flex().flex_col().gap(px(7.)).py(px(8.));
        for (keys, description) in i18n::gui_help() {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.))
                    .child(
                        div()
                            .w(px(150.))
                            .flex_shrink_0()
                            .text_color(p.accent)
                            .child(keys),
                    )
                    .child(div().text_color(p.fg).child(description)),
            );
        }

        div()
            .flex_1()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .py(px(4.))
                    .text_size(px(style::STATUS_SIZE))
                    .text_color(p.dim)
                    .child(i18n::t(
                        "快捷键（按任意键关闭）",
                        "Keyboard shortcuts (any key closes)",
                    )),
            )
            .child(list)
            .into_any_element()
    }

    /// 右键菜单浮层：绝对定位在鼠标位置，超出窗口就往里夹。
    ///
    /// 菜单项每次从 `app.menu_for(row)` 现取（不复存一份），所以收藏状态、
    /// 「历史里还有没有这条」都是实时的。
    fn menu_panel(&self, p: Palette, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.menu?;
        let entries = self.app.menu_for(menu.row);
        if entries.is_empty() {
            return None;
        }
        let selected = menu.selected;
        let items: Vec<(String, PopupPick)> = entries
            .into_iter()
            .map(|(label, action)| {
                (
                    label,
                    PopupPick::Menu {
                        row: menu.row,
                        action,
                    },
                )
            })
            .collect();
        Some(self.popup_list(
            window,
            p,
            cx,
            items,
            Some(selected),
            menu.x,
            menu.y,
            style::MENU_WIDTH,
        ))
    }

    /// 补全候选浮层：贴在输入行下方，竖排。高亮跟随 `completion.index`。
    ///
    /// 只在输入模式显示（列表模式下输入框失焦，没在打字），回车落字见 `handle_key`。
    fn completion_panel(
        &self,
        p: Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.list_mode || self.help {
            return None;
        }
        let completion = self.app.completion.as_ref()?;
        if completion.candidates.is_empty() {
            return None;
        }
        let items: Vec<(String, PopupPick)> = completion
            .candidates
            .iter()
            .map(|candidate| (candidate.clone(), PopupPick::Completion))
            .collect();
        let left = style::PADDING;
        let top = style::PADDING + style::INPUT_HEIGHT + 1.0;
        Some(self.popup_list(
            window,
            p,
            cx,
            items,
            Some(completion.index.unwrap_or(0)),
            left,
            top,
            style::MENU_WIDTH,
        ))
    }

    /// 浮层的统一绘制（右键菜单与补全候选共用，别各写一套）。
    #[allow(clippy::too_many_arguments)]
    fn popup_list(
        &self,
        window: &Window,
        p: Palette,
        cx: &mut Context<Self>,
        items: Vec<(String, PopupPick)>,
        selected: Option<usize>,
        left: f32,
        top: f32,
        width: f32,
    ) -> AnyElement {
        let height = items.len() as f32 * style::MENU_ROW + style::MENU_PAD * 2.0;
        let size = window.bounds().size;
        let left = left.min(f32::from(size.width) - width - 8.0).max(4.0);
        let top = top.min(f32::from(size.height) - height - 8.0).max(4.0);

        let mut list = div()
            .flex()
            .flex_col()
            .w(px(width))
            .p(px(style::MENU_PAD))
            .rounded(px(6.0))
            .border(px(1.0))
            .border_color(p.accent)
            // 比面板实一点：浮层下面还压着列表文字，太透会看不清
            .bg(style::with_alpha(p.background, 0.97));

        for (index, (label, pick)) in items.into_iter().enumerate() {
            let highlighted = selected == Some(index);
            let click = cx.listener(
                move |panel: &mut Panel, _: &gpui::ClickEvent, window, cx| {
                    panel.menu = None;
                    match pick {
                        PopupPick::Menu { row, action } => {
                            let hide = panel.app.run_menu(row, action);
                            if hide {
                                panel.app.should_hide = false;
                                panel.hide(window);
                            }
                        }
                        PopupPick::Completion => panel.app.complete_to(index),
                    }
                    cx.notify();
                },
            );
            let mut item = div()
                .id(("popup-item", index))
                .w_full()
                .h(px(style::MENU_ROW))
                .px(px(10.0))
                .flex()
                .items_center()
                .rounded(px(4.0))
                .text_size(px(style::MENU_SIZE))
                .text_color(if highlighted { p.accent } else { p.fg })
                .hover(|style| style.bg(p.row_hover))
                .on_click(click)
                .child(label);
            if highlighted {
                item = item.bg(p.row_hover);
            }
            list = list.child(item);
        }

        div()
            .absolute()
            .left(px(left))
            .top(px(top))
            .child(list)
            .into_any_element()
    }

    /// 状态栏：左 = 状态消息 / provider 说明，右 = 选中位置
    fn status_bar(&self, p: Palette) -> AnyElement {
        let (left, color) = match &self.app.status {
            Some((message, true)) => (message.clone(), p.bad),
            Some((message, false)) => (message.clone(), p.good),
            // 列表模式：状态栏换成键位提示（不然看不出「现在在操作列表」）
            None if self.app.in_history() => (i18n::hint_history_mode().to_string(), p.muted),
            None if self.list_mode => (i18n::hint_list_mode().to_string(), p.muted),
            None => (self.app.active_description().to_owned(), p.muted),
        };
        let position = match self.app.list_state.selected() {
            Some(index) => format!("{}/{}", index + 1, self.app.items.len()),
            None => String::new(),
        };

        div()
            .h(px(style::STATUS_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .text_size(px(style::STATUS_SIZE))
            .child(div().text_color(color).child(left))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(div().text_color(p.faint).child(position))
                    // 键位说明进二级菜单：按 `?` 打开
                    .child(
                        div()
                            .text_color(p.dim)
                            .child(i18n::t("? 键位", "? keys")),
                    ),
            )
            .into_any_element()
    }
}

/// 行首类型列的图标来源。
///
/// 优先级：应用位图 > Nerd Font 字形 > 没有（画 chip）。
/// 字形这一档让文件 / 文件夹 / 网页不用任何图片就能有图标 ——
/// 字体自带 Nerd Font（见 [`glyphs`]）。
#[derive(Clone)]
enum RowIcon {
    None,
    /// 应用 exe 的位图（[`appicon`]）
    Image(Arc<RenderImage>),
    /// 文件 / 文件夹 / 网页的 Nerd Font 字形
    Glyph(char),
}

impl RowIcon {
    fn is_some(&self) -> bool {
        !matches!(self, RowIcon::None)
    }
}

struct RowSnapshot {
    index: usize,
    columns: Vec<String>,
    badge: &'static str,
    /// 类型列画什么。有值时**顶替** chip 占那一列；`None` 时回落到类型胶囊。
    icon: RowIcon,
    color: Rgba,
    /// 是否是选中行（选中行不做 hover 高亮，否则会盖住 marker）
    selected: bool,
    favorite: bool,
    /// 开关类条目不可用（灰掉，提示是死项）
    unavailable: bool,
    /// 选择模式下的跳转序号（1–9）
    number: Option<usize>,
    /// chip 的点亮进度（0 = 灰底灰字，1 = 类型色底深色字）
    chip_progress: f32,
    /// 超宽时向左移动的像素（负 margin，实现左右滚动）
    shift: f32,
    /// 附注列同理
    note_shift: f32,
    /// 控件行的状态（文本 + 颜色）：`开` / `关` / 选项 / 数值 / 动作说明。
    /// 普通条目为 `None`（不占列宽）。
    state: Option<(String, Rgba)>,
    /// 卡片第二行：路径 / 分组等次要信息（已去掉用作右侧的那一列）
    secondary: String,
    /// 卡片右侧的尾巴：没控件时用最后一列（次数 / 时间），否则 `None`
    trailing: Option<String>,
}

/// 行内固定列的宽度（`number` 只在选择模式下占位）
#[derive(Clone, Copy)]
struct RowMetrics {
    title: f32,
    note: f32,
    /// 右侧尾巴 / 状态列宽度
    state: f32,
    /// 卡片模式第二行可用的宽度
    secondary: f32,
}

/// 画一行结果卡片（普通模式）。
///
/// 宽度必须显式给（`w(px(n))`）——GPUI 的 `truncate()` 只对确定宽度的元素生效，
/// `flex_1` 的容器会被内容撑开、文字画到窗口外。
/// 右键菜单的状态：作用在哪一行、画在哪、键盘高亮第几项。
#[derive(Debug, Clone, Copy)]
struct MenuState {
    row: usize,
    x: f32,
    y: f32,
    /// 键盘高亮项（鼠标打开时先落在 0，↑↓ 移动、Enter 执行）
    selected: usize,
}

/// 浮层里点一下要做什么：右键菜单项 / 补全候选。两者共用 `popup_list` 的绘制。
#[derive(Clone, Copy)]
enum PopupPick {
    /// 右键菜单：第 `row` 行的某个动作
    Menu {
        row: usize,
        action: crate::app::MenuAction,
    },
    /// 补全候选：直接应用第 `index` 个
    Completion,
}

/// 一行的左键交互（卡片行 / 密度行共用，别两边各写一份 —— 容易漏改一边）。
///
/// 单击 = 选中，双击 = 回车；右键走 [`row_right_click_handler`]。
fn row_click_handler(
    panel: &WeakEntity<Panel>,
    index: usize,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static {
    let panel = panel.clone();
    move |event, window, cx| {
        // 右键也会走 click 事件：这里只认左键（否则右键单击会被当成「选中 + 关菜单」
        // 之外的意外行为，双击右键更会直接执行）
        let double = matches!(
            event,
            gpui::ClickEvent::Mouse(mouse)
                if mouse.down.button == gpui::MouseButton::Left && mouse.down.click_count >= 2
        );
        let _ = panel.update(cx, |panel, cx| {
            panel.menu = None;
            // 点击列表 = 焦点交给列表（输入框失焦）
            panel.list_mode = true;
            panel.hint_open = true;
            panel.app.list_state.select(Some(index));
            panel.aim_marker(index as f32 * panel.row_height());
            panel.animate();
            if double {
                panel.run_selected(window, cx);
            }
            cx.notify();
        });
    }
}

/// 一行的右键：选中该行并在鼠标位置弹菜单。没有可选项就不弹。
fn row_right_click_handler(
    panel: &WeakEntity<Panel>,
    index: usize,
) -> impl Fn(&gpui::MouseDownEvent, &mut Window, &mut gpui::App) + 'static {
    let panel = panel.clone();
    move |event, _window, cx| {
        let x = f32::from(event.position.x);
        let y = f32::from(event.position.y);
        let _ = panel.update(cx, |panel, cx| {
            panel.app.list_state.select(Some(index));
            panel.aim_marker(index as f32 * panel.row_height());
            panel.animate();
            panel.menu = if panel.app.menu_for(index).is_empty() {
                None
            } else {
                Some(MenuState {
                    row: index,
                    x,
                    y,
                    selected: 0,
                })
            };
            cx.notify();
        });
    }
}

fn render_row(
    row: &RowSnapshot,
    p: Palette,
    metrics: RowMetrics,
    panel: &WeakEntity<Panel>,
) -> AnyElement {
    let title = row.columns.first().cloned().unwrap_or_default();
    let note = note_text_for_row(row);
    let fg = if row.unavailable { p.faint } else { p.fg };

    let card = div()
        .id(("row", row.index))
        .h(px(style::ROW_HEIGHT))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(style::ROW_GAP_X))
        .px(px(style::ROW_PAD_X))
        .rounded(px(style::ROW_RADIUS))
        .whitespace_nowrap();

    // 选中行的底色来自 marker（背景层），这里再挂 hover 会把它盖掉，所以只给未选中行加
    let card = if row.selected {
        card
    } else {
        card.hover(|style| style.bg(p.row_hover))
    };

    // 选中底色与左侧绿条由列表容器里的「选框」（marker）统一画；
    // 绿条是 marker 的左边框，不占内容宽度，所以这里不再留占位（列表能整体左移）。
    let card = card
        .child(if let Some(n) = row.number {
            // 选择模式（Shift+Tab）下的 1-9 跳转序号，平时不占位
            div()
                .w(px(style::NUMBER_WIDTH))
                .flex_shrink_0()
                .text_size(px(style::NOTE_SIZE))
                .text_color(p.dim)
                .child(n.to_string())
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .child(
            // 收藏星标（未收藏也占位，保证列对齐）
            div()
                .w(px(style::STAR_WIDTH))
                .flex_shrink_0()
                .text_color(p.warn)
                .child(if row.favorite { "\u{2605}" } else { "" }),
        )
        .child(
            // 类型列：有应用图标就画图标，没图标画胶囊标签（见 [`badge_cell`]）
            badge_cell(row, p),
        )
        .child(
            // 标题：外层定宽裁剪，内层用负 margin 左移 = 左右滚动
            div()
                .w(px(metrics.title))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(
                    div()
                        .ml(px(-row.shift))
                        .whitespace_nowrap()
                        .text_size(px(style::ROW_SIZE))
                        .text_color(fg)
                        .child(title),
                ),
        )
        .child(
            // 附注列：其余列拼起来，选中行超宽时同样左右滚动
            div()
                .w(px(metrics.note))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(
                    div()
                        .ml(px(-row.note_shift))
                        .whitespace_nowrap()
                        .text_size(px(style::NOTE_SIZE))
                        .text_color(p.dim)
                        .child(note),
                ),
        )
        .child(
            // 状态列（`:set` / 开关）：TUI 里由 `ui.rs` 按 `Control` 追加，
            // GUI 这边同样单独占一列（之前根本没画，所以只剩「标题 + 附注」两列）。
            div()
                .w(px(metrics.state))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(style::NOTE_SIZE))
                .text_color(row.state.as_ref().map_or(p.dim, |(_, color)| *color))
                .child(
                    row.state
                        .as_ref()
                        .map(|(label, _)| label.clone())
                        .unwrap_or_default(),
                ),
        )
        .on_click(row_click_handler(panel, row.index))
        .on_mouse_down(
            gpui::MouseButton::Right,
            row_right_click_handler(panel, row.index),
        );

    // `uniform_list` 的行高 = 第一项高度，间距只能塞进行高里
    div()
        .w_full()
        .h(px(style::ROW_HEIGHT + style::ROW_GAP))
        .flex()
        .items_center()
        .child(card)
        .into_any_element()
}

/// 类型列：有应用图标就画图标（顶替 chip），否则画胶囊标签。
///
/// 两种都占 `BADGE_WIDTH` 宽，所以列宽计算不用跟着变。
/// 类型列的「文字色」：未选中 = 类型色，选中 = 背景色（chip 反白）。
///
/// **只给 chip 的文字用**。Nerd Font 图标没有底色，按这套就会在选中时
/// 变成背景色 → 看着像图标消失，所以它用 [`icon_fg`]。
fn chip_fg(row: &RowSnapshot, p: &Palette) -> Rgba {
    style::mix(row.color, p.background, row.chip_progress)
}

/// 字形图标的颜色：**未选中是中性灰，选中才上类型色**。
///
/// 和 chip 的底色同一条曲线（灰 → 彩），但用 `p.dim` 而不是半透明类型色 ——
/// 半透明的绿 / 红在深色面板上仍然是有色的，看着像「没生效」；中性灰才是真的「未选中」。
/// chip 的文字是反的（选中反白成深色），图标没有底色，按那套会在选中时消失。
fn icon_fg(row: &RowSnapshot, p: &Palette) -> Rgba {
    style::mix(p.dim, row.color, row.chip_progress)
}

fn badge_cell(row: &RowSnapshot, p: Palette) -> AnyElement {
    let slot = div()
        .w(px(style::BADGE_WIDTH))
        .h(px(if row.icon.is_some() {
            style::ICON_SIZE
        } else {
            style::BADGE_HEIGHT
        }))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center();

    match row.icon.clone() {
        RowIcon::Image(icon) => slot
            .child(
                img(icon)
                    .w(px(style::ICON_SIZE))
                    .h(px(style::ICON_SIZE)),
            )
            .into_any_element(),
        // Nerd Font 字形：文件 / 文件夹 / 网页。字体本身带图标，不需要图片。
        //
        // 居中方式：`justify_start` + `pl(GLYPH_PAD_LEFT)`（见那个常量的注释 ——
        // 这个字体的字形 advance 是 20 逻辑像素、ink 又偏右，`text_center` / `.w()`
        // 在文本元素上都不起作用）。
        RowIcon::Glyph(glyph) => div()
            .w(px(style::BADGE_WIDTH))
            .h(px(style::ICON_SIZE))
            .flex_shrink_0()
            .flex()
            .items_center()
            // 不用 `justify_center` + 负 margin：flex 会把 margin 算进居中、抵消修正；
            // 直接定左内边距，位置可预测（见 `GLYPH_PAD_LEFT` 的注释）
            .justify_start()
            .pl(px(style::GLYPH_PAD_LEFT))
            .child(
                div()
                    .text_size(px(style::GLYPH_SIZE))
                    .text_color(icon_fg(row, &p))
                    .child(glyph.to_string()),
            )
            .into_any_element(),
        // chip：胶囊底；未选中灰底 + 类型色字，选中行反白成类型色底 + 深色字
        RowIcon::None => slot
            .rounded(px(style::BADGE_RADIUS))
            .bg(style::mix(p.panel, row.color, row.chip_progress))
            .text_size(px(style::BADGE_SIZE))
            .text_color(chip_fg(row, &p))
            .child(row.badge)
            .into_any_element(),
    }
}

/// mini chip：卡片第二行、图标下面那个小的类型标签。
///
/// 只在**有图标**的行画（[`render_card_row`] 里判断）：没图标的行第一行已经是 chip，
/// 第二行再写一遍是同一个信息两次。
fn mini_chip(row: &RowSnapshot, p: Palette) -> AnyElement {
    div()
        .w(px(style::MINI_CHIP_WIDTH))
        .h(px(style::MINI_CHIP_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(style::MINI_CHIP_RADIUS))
        .bg(style::mix(p.panel, row.color, row.chip_progress))
        .text_size(px(style::MINI_CHIP_SIZE))
        .text_color(chip_fg(row, &p))
        .child(row.badge)
        .into_any_element()
}

/// `command`（`.lnk` / exe / 裸命令）→ 图标。
///
/// 找图标源这件事交给 [`appicon::exe_for`]：它有三层兜底（直接是 exe →
/// `.cmd` / 无扩展名 shim 向上找同名 exe → 开始菜单索引按标题找 lnk）。
fn appicon_for(command: &str, title: &str) -> Option<Arc<RenderImage>> {
    // UWP（`ms-windows-store:` / `ms-settings:`）没有 exe，图标要从 shell 命名空间取
    if let Some(item) = appicon::shell_item_for(command)
        && let Some(icon) = appicon::load(std::path::Path::new(&item))
    {
        return Some(icon);
    }
    let exe = appicon::exe_for(command, title)?;
    // MSIX 返回的可能是 shell:AppsFolder 路径（不是真实文件），SHELL 仍能解析
    if exe.is_file() || exe.to_string_lossy().starts_with("shell:") {
        return appicon::load(&exe);
    }
    None
}

/// 体检（`--icons`）：配置里每个应用最终能不能拿到图标、来源是哪一步。
///
/// 排查「某一行没有图标」时用它：能区分是**解析不到 exe**（第一列都是 ✗）、
/// **exe 在但 SHELL 提取失败**、还是 **Steam 本地没缓存封面**。
pub fn icon_report(apps: &[crate::config::AppEntry]) -> Vec<(String, String)> {
    apps.iter()
        .map(|app| {
            let command = app.command.as_str();
            let detail = if let Some(icon) = app.icon.as_deref() {
                let path = std::path::Path::new(icon);
                if !path.is_file() {
                    format!("✗ 自定义图标不存在 {icon}")
                } else if appicon::load_image(path).is_some() {
                    format!("✓ 自定义 {icon}")
                } else {
                    format!("✗ 自定义图标解码失败 {icon}")
                }
            } else if let Some(item) = appicon::shell_item_for(command) {
                match appicon::load(std::path::Path::new(&item)) {
                    Some(_) => format!("✓ UWP {item}"),
                    None => format!("✗ UWP 取图失败 {item}"),
                }
            } else if let Some(exe) = appicon::exe_for(command, &app.name) {
                let text = exe.to_string_lossy();
                if text.starts_with("shell:") {
                    match appicon::load(&exe) {
                        Some(_) => format!("✓ {text}"),
                        None => format!("✗ shell 命名空间取图失败 {text}"),
                    }
                } else if !exe.is_file() {
                    format!("✗ 路径不存在 {text}")
                } else if appicon::load(&exe).is_some() {
                    format!("✓ {text}")
                } else {
                    format!("✗ SHELL 提取失败 {text}")
                }
            } else if steamicon::appid(command).is_some() {
                match steamicon::load(command) {
                    Some(_) => "✓ Steam 封面".to_string(),
                    None => format!(
                        "✗ Steam 无本地封面（appid {}）",
                        steamicon::appid(command).unwrap_or(0)
                    ),
                }
            } else {
                "✗ 解析不到 exe，也没有 Steam / UWP 来源".to_string()
            };
            (app.name.clone(), detail)
        })
        .collect()
}

/// 一条 `Launch` 的图标：先按 `.exe` / `.lnk` 提取，再试 Steam 的本地封面。
///
/// 顺序不能反：`steam://` 这种协议没有可提取的文件，`exe_for` 会走到开始菜单索引，
/// 只有真装了 Steam 且标题能对上时才会命中，那种情况用 exe 图标也说得过去。
fn launch_icon(command: &str, title: &str) -> Option<Arc<RenderImage>> {
    appicon_for(command, title).or_else(|| steamicon::load(command))
}

/// 两行卡片（默认形态）：第一行标题 + 右侧尾巴，第二行路径 / 分组（dim 小字）。
///
/// `Ctrl+Tab` 会切回 [`render_row`] 的单行对齐表（密度模式）。
fn render_card_row(
    row: &RowSnapshot,
    p: Palette,
    metrics: RowMetrics,
    panel: &WeakEntity<Panel>,
) -> AnyElement {
    let title = row.columns.first().cloned().unwrap_or_default();
    let fg = if row.unavailable { p.faint } else { p.fg };

    // 右侧：控件状态（开 / 关 / 数值）优先，否则次数 / 时间
    let trailing = row
        .state
        .clone()
        .or_else(|| row.trailing.clone().map(|text| (text, p.dim)));

    let head = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(style::ROW_GAP_X))
        .child(if let Some(n) = row.number {
            div()
                .w(px(style::NUMBER_WIDTH))
                .flex_shrink_0()
                .text_size(px(style::NOTE_SIZE))
                .text_color(p.dim)
                .child(n.to_string())
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .child(
            div()
                .w(px(style::STAR_WIDTH))
                .flex_shrink_0()
                .text_color(p.warn)
                .child(if row.favorite { "\u{2605}" } else { "" }),
        )
        .child(badge_cell(row, p))
        .child(
            // 标题：外层定宽裁剪，内层负 margin 左移 = 左右滚动
            div()
                .w(px(metrics.title))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(
                    div()
                        .ml(px(-row.shift))
                        .whitespace_nowrap()
                        .text_size(px(style::ROW_SIZE))
                        .text_color(fg)
                        .child(title),
                ),
        )
        .child(
            div()
                .w(px(metrics.state))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(style::NOTE_SIZE))
                .text_color(trailing.as_ref().map_or(p.dim, |(_, color)| *color))
                .child(
                    trailing
                        .map(|(text, _)| text)
                        .unwrap_or_default(),
                ),
        );

    // 第二行：图标下面挂 mini chip（只在这一行**有图标**时画），再往右是路径 / 分组。
    //
    // 结构与第一行**镜像**（number / star / `BADGE_WIDTH` 列 + 同一个 gap），
    // 所以副标题起点天然和标题左对齐，不用再硬编码一个缩进常量。
    let sub = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(style::ROW_GAP_X))
        .child(if row.number.is_some() {
            div()
                .w(px(style::NUMBER_WIDTH))
                .flex_shrink_0()
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .child(div().w(px(style::STAR_WIDTH)).flex_shrink_0())
        .child(
            div()
                .w(px(style::BADGE_WIDTH))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(if row.icon.is_some() {
                    mini_chip(row, p)
                } else {
                    // 没图标时这一列留空（第一行已经有 chip 了）
                    div().into_any_element()
                }),
        )
        .child(
            div()
                .w(px(metrics.secondary))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(
                    div()
                        .ml(px(-row.note_shift))
                        .whitespace_nowrap()
                        .text_size(px(style::NOTE_SIZE))
                        .text_color(p.dim)
                        .child(row.secondary.clone()),
                ),
        );

    let card = div()
        .id(("card", row.index))
        .h(px(style::CARD_HEIGHT))
        .w_full()
        .flex()
        .flex_col()
        .justify_center()
        // 两行之间不留缝：mini chip 贴着图标下面，看着是一整块
        .gap(px(0.))
        .px(px(style::ROW_PAD_X))
        .rounded(px(style::ROW_RADIUS))
        .whitespace_nowrap();

    // 选中行的底色由 marker 画，未选中行只挂 hover（卡片不铺底色——用户要的是
    // 两行结构，不是一张张色块）。
    let card = if row.selected {
        card
    } else {
        card.hover(|style| style.bg(p.row_hover))
    };

    div()
        .id(("card-row", row.index))
        .w_full()
        .h(px(style::CARD_HEIGHT + style::ROW_GAP))
        .flex()
        .items_center()
        .child(card.child(head).child(sub))
        .on_click(row_click_handler(panel, row.index))
        .on_mouse_down(
            gpui::MouseButton::Right,
            row_right_click_handler(panel, row.index),
        )
        .into_any_element()
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 轮询循环自愈：它死了以后图标 / 光标闪烁 / 状态回落全停，但面板看上去还在
        // （2026-11-23 开机后实测）。先确保「能收后台结果」这条路通着。
        self.ensure_poll(window, cx);

        // 后台查询结果（provider 在工作线程里跑，走 mpsc）
        self.app.drain_events();
        // 图标 / favicon / Steam 封面也顺手收一次：循环挂了也照样能补图，
        // 而且这里不 notify（画面本来就在重绘）。
        let _ = self.collect_background();

        // 选中项跟手滚动（键盘 ↑↓ / 鼠标点击都走这里）
        let selected = self.app.list_state.selected();
        if selected != self.last_selected {
            // 先记下「上一行的选中项」，再更新 —— 顺序反了的话旧行永远不渐隐
            self.chip_from = self.last_selected;
            self.last_selected = selected;
            // detail 模式没有滑动选框，沿用时间渐变
            self.chip_fade_start = std::time::Instant::now();
            // 滚动动画从头开始（每换一行都从「贴左边」开始走）
            self.scroll_started = std::time::Instant::now();
        }

        // 记录待查询时间：输入变了但后台还没回来时，先稳住当前高度（最多暂缓 80ms），
        // 避免拿过期 `items` 把窗口先撑大再缩回造成跳动。
        if self.app.pending {
            if self.pending_since.is_none() {
                self.pending_since = Some(std::time::Instant::now());
            }
        } else {
            self.pending_since = None;
        }
        let hold_resize = self.app.pending
            && !self.help
            && self
                .pending_since
                .is_some_and(|at| at.elapsed() < Duration::from_millis(80));
        self.holding_resize = hold_resize;

        // 高度跟内容走（紧凑态只有输入行、出结果后向下展开）。
        // 用 `window.on_next_frame` 推后一帧再 resize：直接在 render 里调会触发
        // 同步 relayout/render → "cannot update Panel while it is already being updated"。
        // 尺寸是**逻辑像素**，GPUI 自己会处理 DPI（Win32 SetWindowPos 那条路走不通：
        // 请求 132px 实际窗口还是 66px，说明系统按 DPI 又缩了一次）。
        let current = f32::from(window.bounds().size.height);
        let still_compact_window = current <= self.compact_height() + 2.0;

        if !hold_resize {
            let wanted = self.desired_height().min(self.max_height);
            if (current - wanted).abs() <= 1.0 {
                self.pending_resize = None;
            } else if self
                .pending_resize
                .is_none_or(|queued| (queued - wanted).abs() > 0.5)
            {
                self.pending_resize = Some(wanted);
                let width = window.bounds().size.width;
                window.on_next_frame(move |window, _cx| {
                    window.resize(size(width, px(wanted)));
                });
            }
        }

        // 在 SetWindowPos 真正把窗口撑大前，若窗口仍停在紧凑高度，先只画输入行，
        // 避免 status_bar / 列表强行把 input_row 挤扁，也保证 120ms 淡入从窗口扩开时起跑。
        let compact_now = (self.compact() && !self.help) || still_compact_window;
        if self.was_compact && !compact_now {
            self.reveal_started = std::time::Instant::now();
        }
        self.was_compact = compact_now;

        if self.logged_rows == usize::MAX {
            debug_log(&format!(
                "window bounds={:?} scale={}",
                window.bounds(),
                window.scale_factor()
            ));
        }

        // 输入框内容变了就记一行（排查 IME 提交 / 双插入）
        if self.app.input != self.logged_input {
            self.logged_input = self.app.input.clone();
            debug_log(&format!(
                "input={:?} cursor={} preedit={:?}",
                self.app.input, self.app.cursor, self.preedit
            ));
        }

        // 结果条数变了就记一行（`TUPA_GUI_LOG` 只用于开发期排查）
        if self.app.items.len() != self.logged_rows {
            self.logged_rows = self.app.items.len();
            let head = self
                .app
                .items
                .first()
                .and_then(|item| item.columns.first())
                .cloned()
                .unwrap_or_default();
            debug_log(&format!(
                "rows={} sel={:?} first={head:?}",
                self.app.items.len(),
                self.app.list_state.selected(),
            ));
        }

        self.scale = window.scale_factor().max(0.5);

        // 窗口外观要等**首帧渲染**时再设：`open_window` 的那个闭包里调太早，
        // GPUI 之后还会 show / resize，把 DWM 的 frame 状态（边框、阴影）重置回去。
        if !self.frame_applied {
            self.frame_applied = true;
            if let Err(error) = frame::apply(window, self.always_on_top, self.rounded) {
                crate::tray::log(&format!("[tupa-gui] 窗口外观设置失败：{error:#}"));
            }
            if self.acrylic_on {
                let result = if self.opaque_fallback {
                    acrylic::disable(window)
                } else {
                    acrylic::enable(window, self.palette.background, self.opacity)
                };
                if let Err(error) = result {
                    crate::tray::log(&format!("[tupa-gui] 亚克力没挂上：{error:#}"));
                }
            }
        }

        // 透明可用性刚变过：重新下发 accent policy（不可用时关掉，恢复时重开）
        if self.acrylic_refresh {
            self.acrylic_refresh = false;
            if self.acrylic_on {
                let result = if self.opaque_fallback {
                    acrylic::disable(window)
                } else {
                    acrylic::enable(window, self.palette.background, self.opacity)
                };
                if let Err(error) = result {
                    crate::tray::log(&format!("[tupa-gui] 亚克力切换失败：{error:#}"));
                }
            }
        }

        let p = self.palette;
        let compact = compact_now;
        let reveal = (self.reveal_started.elapsed().as_secs_f32() / style::REVEAL_SECS).min(1.0);

        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(if self.opaque_fallback {
                // 亚克力被系统关掉时，窗口底是白的 —— 再半透明就什么都看不清了
                p.background
            } else {
                style::with_alpha(p.background, self.opacity)
            })
            // `rounded` 时 WinRT CompositionGeometricClip 与内容圆角共用同一半径
            .rounded(px(if self.rounded { style::WINDOW_RADIUS } else { 0.0 }))
            .border(px(style::BORDER))
            .border_color(p.accent)
            .p(px(style::PADDING))
            .font_family(style::FONT)
            .font_weight(style::FONT_WEIGHT)
            .text_color(p.fg)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .child(self.input_row(window, p, cx));

        // 紧凑形态（刚呼出、还没输入）：只有一条输入行，分隔线 / 列表 / 状态栏都不画
        if !compact {
            let body = if self.help {
                self.help_panel(p)
            } else {
                self.body(window, cx, p)
            };
            // 展开时淡入（0 → 1，120ms）
            let body = if reveal < 1.0 {
                div().flex_1().w_full().opacity(reveal).child(body).into_any_element()
            } else {
                body
            };
            root = root
                .child(self.separator(p))
                .child(body)
                .child(self.status_bar(p));
        }

        // 浮层画在最上层（root 的最后一个 child）：右键菜单优先，其次补全候选
        if let Some(menu) = self.menu_panel(p, window, cx) {
            root = root.child(menu);
        } else if let Some(completion) = self.completion_panel(p, window, cx) {
            root = root.child(completion);
        }

        // 动画由 vsync 驱动：还有东西在动就注册「下一帧」回调，回调里推进动画并重绘。
        // 用定时器 notify 会和屏幕刷新（这台 120Hz）互相挤，表现就是卡卡的。
        self.schedule_animation(window, cx);

        root
    }
}

/// 左右滚动的位移（像素）：走到底 → 停一会儿 → 走回来 → 停一会儿，循环。
fn ping_pong(overflow: f32, elapsed: f32) -> f32 {
    if overflow <= 0.0 {
        return 0.0;
    }
    let speed = style::SCROLL_SPEED;
    let pause = style::SCROLL_PAUSE;
    let travel = overflow / speed;
    let cycle = (travel + pause) * 2.0;
    let t = elapsed % cycle;

    if t < travel {
        t * speed
    } else if t < travel + pause {
        overflow
    } else if t < travel + pause + travel {
        overflow - (t - travel - pause) * speed
    } else {
        0.0
    }
}

/// 除了第一列之外的所有列，用 " · " 拼起来
/// 状态列的颜色（和 TUI 的 `ui::state_style` 一致：开=绿、关=灰、选项/数值=强调色）
fn control_color(control: &crate::providers::Control, p: &Palette) -> Rgba {
    use crate::providers::Control;
    match control {
        Control::Toggle { value: true } => p.good,
        Control::Toggle { value: false } => p.dim,
        Control::Choice { .. } | Control::Number { .. } => p.accent,
        Control::Action { .. } => p.muted,
        Control::Loading | Control::Unavailable => p.faint,
        Control::Run => p.dim,
    }
}

/// 卡片两行怎么拆：`columns[0]` 是标题；最后一列当右侧尾巴（次数 / 时间），
/// 剩下的拼成第二行。控件行不抽尾巴（右侧显示 control 的 label）。
fn card_parts(item: &crate::providers::Item) -> (String, Option<String>) {
    let title = item.columns.first().map(String::as_str).unwrap_or("");
    let mut rest: Vec<&str> = item.columns.iter().skip(1).map(String::as_str).collect();

    let trailing = if !item.control.is_control() && item.columns.len() >= 3 {
        rest.pop().map(str::to_string)
    } else {
        None
    };

    let secondary = rest
        .into_iter()
        .filter(|value| !value.is_empty() && *value != title)
        .collect::<Vec<_>>()
        // 用竖线分隔而不是「 · 」：第二行往往有 2–3 段（路径 / 分组 / 时间），
        // 中点跟汉字挤在一起时边界看不清。
        .join(" │ ");
    (secondary, trailing)
}

fn note_text(item: &crate::providers::Item) -> String {
    item.columns
        .iter()
        .skip(1)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn note_text_for_row(row: &RowSnapshot) -> String {
    row.columns
        .iter()
        .skip(1)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" · ")
}

/// 用真实字形排版量一段文本的宽度（不猜「一格多少像素」，`❯` 这种全角字符也准）
fn text_width(window: &Window, text: &str, size: f32) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let run = gpui::TextRun {
        len: text.len(),
        font: gpui::font(style::FONT),
        color: gpui::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let shaped = window
        .text_system()
        .shape_line(text.to_string().into(), px(size), &[run], None);
    f32::from(shaped.width)
}

/// 文本的「显示宽度」（宽字符算 2）
fn display_width(text: &str) -> usize {
    use unicode_width::UnicodeWidthChar;
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// 把 Panel 注册成窗口的输入处理器（IME 与普通字符都走它）
fn register_input_handler(
    bounds: Bounds<gpui::Pixels>,
    focus: &FocusHandle,
    entity: gpui::Entity<Panel>,
    window: &mut Window,
    cx: &mut gpui::App,
) {
    window.handle_input(
        focus,
        gpui::ElementInputHandler::new(bounds, entity),
        cx,
    );
}

/// 把一行写进 `TUPA_GUI_LOG` 指向的文件（不设这个环境变量就什么都不做）
fn debug_log(message: &str) {
    use std::io::Write;

    let Ok(path) = std::env::var("TUPA_GUI_LOG") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{message}");
    }
}

/// 已经有面板窗口了吗？有就叫到前面。
#[cfg(windows)]
fn focus_existing() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsWindowVisible, SW_SHOW, SetForegroundWindow, ShowWindow,
    };

    let hwnd = crate::util::find_panel(PanelKind::Gui);
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetForegroundWindow(hwnd);
    }
    true
}

/// 把 GUI 面板窗口变成「浮层」：去掉 `WS_EX_APPWINDOW`、换上 `WS_EX_TOOLWINDOW`。
///
/// GPUI 只有 `WindowKind::Normal` 才保留 `WS_THICKFRAME`（可拖边缩放），代价是
/// 会带 `WS_EX_APPWINDOW`（占任务栏 + 进 Alt-Tab）。这一步把两边要的都拿回来。
/// `PopUp` 虽然天然是 TOOLWINDOW，但 `dwstyle = 0`，压根不可缩放。
#[cfg(windows)]
fn make_overlay_window() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };

    let hwnd = crate::util::find_panel(PanelKind::Gui);
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let extended = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let wanted = (extended & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW;
        if wanted == extended {
            return;
        }
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, wanted as isize);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );

    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{Action, Item, Kind};
    use std::path::PathBuf;

    fn item(columns: &[&str]) -> Item {
        Item::new(
            Kind::App,
            columns.iter().map(|s| s.to_string()).collect(),
            Action::Open(PathBuf::from("x")),
        )
    }

    /// 最后一列当右侧尾巴（次数 / 时间），其余进第二行
    #[test]
    fn card_parts_takes_last_column_as_trailing() {
        let (secondary, trailing) = card_parts(&item(&["Code", "code", "19 次"]));
        assert_eq!(secondary, "code");
        assert_eq!(trailing.as_deref(), Some("19 次"));
    }

    /// 第二行多段之间用竖线分隔（中点跟汉字挤在一起看不清边界）
    #[test]
    fn card_parts_separates_segments_with_a_bar() {
        let (secondary, trailing) = card_parts(&item(&["标题", r"D:\a", "网络", "3 天前"]));
        assert_eq!(secondary, r"D:\a │ 网络");
        assert_eq!(trailing.as_deref(), Some("3 天前"));
    }

    /// 第二行与标题重复（home 里 web 条目的 URL 出现了两次）就不显示
    #[test]
    fn card_parts_drops_duplicate_of_title() {
        let (secondary, _) = card_parts(&item(&["https://x", "https://x", "5 次"]));
        assert_eq!(secondary, "");
    }

    /// 两列时没有尾巴，整列都是第二行
    #[test]
    fn card_parts_keeps_two_column_items_intact() {
        let (secondary, trailing) = card_parts(&item(&["Downloads", "D:\\"]));
        assert_eq!(secondary, "D:\\");
        assert_eq!(trailing, None);
    }

    /// `glyph_for`：Kind 优先于 Action，其余按 Action 分流
    #[test]
    fn glyphs_by_kind_and_action() {
        let one = |kind: Kind, action: Action| Item::new(kind, Vec::new(), action);
        let glyph = |kind: Kind, action: Action| Panel::glyph_for(&one(kind, action));

        // Kind 比 Action 更具体
        assert_eq!(
            glyph(Kind::History, Action::FillInput("x".into())),
            Some(glyphs::CLOCK)
        );
        // 同一条 FillInput，命令列表是问号、别处是箭头
        assert_eq!(
            glyph(Kind::Help, Action::FillInput("x".into())),
            Some(glyphs::QUESTION)
        );
        assert_eq!(
            glyph(Kind::Command, Action::FillInput("x".into())),
            Some(glyphs::ARROW)
        );
        // :set 的开关与普通动作项
        let set = Action::SetControl {
            id: "x".into(),
            value: "1".into(),
        };
        assert_eq!(glyph(Kind::Switch, set.clone()), Some(glyphs::TOGGLE));
        assert_eq!(glyph(Kind::Setting, set), Some(glyphs::COG));
        // 终端系
        let term = Action::LaunchInTerminal {
            command: "yazi".into(),
            dir: None,
        };
        assert_eq!(glyph(Kind::Command, term), Some(glyphs::TERMINAL));
        assert_eq!(
            glyph(
                Kind::Command,
                Action::RunCommand {
                    command: "x".into(),
                    elevated: false,
                    background: true,
                }
            ),
            Some(glyphs::TERMINAL)
        );
        // 博客：服务器 / 停止 / 铅笔
        assert_eq!(
            glyph(
                Kind::Web,
                Action::BlogPreview {
                    dir: PathBuf::new(),
                    url: "http://127.0.0.1:4000".into(),
                }
            ),
            Some(glyphs::SERVER)
        );
        assert_eq!(
            glyph(
                Kind::Web,
                Action::ServeStop {
                    port: 4000,
                    name: "hexo".into(),
                }
            ),
            Some(glyphs::STOP)
        );
        assert_eq!(
            glyph(
                Kind::Web,
                Action::CreateBlogPost {
                    path: PathBuf::new(),
                    title: "t".into(),
                }
            ),
            Some(glyphs::PENCIL)
        );
        // 文件 / 目录按扩展名走 glyphs::for_path
        assert_eq!(
            glyph(Kind::Dir, Action::Reveal(PathBuf::from("D:\\"))),
            Some(glyphs::FOLDER)
        );
        assert_eq!(
            glyph(
                Kind::File,
                Action::Open(PathBuf::from(r"C:\a\b.md"))
            ),
            Some(glyphs::MARKDOWN)
        );
        assert_eq!(
            glyph(
                Kind::File,
                Action::OpenInEditor {
                    file: PathBuf::from(r"C:\a\b.pdf"),
                    line: 3,
                }
            ),
            Some(glyphs::CODE)
        );
        // 没有图标的 Launch 交回 chip
        assert_eq!(
            glyph(
                Kind::App,
                Action::Launch {
                    command: "steam://rungameid/413150".into(),
                    args: Vec::new(),
                    elevated: false,
                }
            ),
            None
        );
    }
}
