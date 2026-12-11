//! macOS 原生集成：Dock 品牌图标 + 菜单栏状态项（托盘）。
//!
//! cpui 0.1.4 没有托盘 / 原生状态栏 API（Dock 是黑色 exec 图标、菜单栏没有入口），
//! 这里直接用 AppKit（objc2）补齐：
//!
//! - [`install`]：设置 Dock 图标，并创建 `NSStatusItem` + 下拉菜单；
//!   **必须在 AppKit 主线程**（winit 事件循环线程，即 `GuiApp::ui` 首帧里）调用，幂等。
//! - 菜单动作不直接操作窗口，只置原子标志；UI 循环每帧调用 [`take_actions`] 取走并分发
//!   （打开主窗 / 显示隐藏悬浮窗 / 退出），避免在 AppKit 回调里碰 cpui 状态。
//! - 非 macOS 平台上 [`install`] / [`set_tooltip`] 是 no-op，[`take_actions`] 恒为空，
//!   保证 workspace 跨平台可编译。

use std::sync::atomic::{AtomicBool, Ordering};

/// Dock / .app 图标素材（1024×1024 彩色品牌图，`scripts/gen-app-icon.py` 生成）；
/// 设计稿在 `assets/icon-src/app-icon.svg`（squircle 蓝底 + 白勾）。
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon.png");
/// 菜单栏模板图素材（18×18pt 画布 @2x = 36×36，纯黑 + alpha，同上脚本生成）；
/// 设计稿在 `assets/icon-src/tray-template.svg`（1.5pt 描边圆角方框 + 勾）。
#[cfg(target_os = "macos")]
const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray-icon.png");
/// 菜单栏模板图按 18pt 显示（素材 36px，正好 Retina @2x；非 Retina 由 AppKit 缩放）。
#[cfg(target_os = "macos")]
const TRAY_ICON_POINTS: f64 = 18.0;

/// 菜单栏里点过的动作；[`take_actions`] 一次性取走，取走即清零。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TrayActions {
    /// 点了「打开主窗」。
    pub open_main: bool,
    /// 点了「显示 / 隐藏悬浮窗」。
    pub show_float: bool,
    /// 点了「退出 qs-todo」。
    pub quit: bool,
}

impl TrayActions {
    /// 没有任何动作（全部为 false 时可跳过处理）。
    pub fn is_empty(&self) -> bool {
        !self.open_main && !self.show_float && !self.quit
    }
}

/// 菜单回调只写这些标志，由主线程 UI 循环消费。
static OPEN_MAIN: AtomicBool = AtomicBool::new(false);
static SHOW_FLOAT: AtomicBool = AtomicBool::new(false);
static QUIT: AtomicBool = AtomicBool::new(false);

/// 设置 Dock 图标 + 创建菜单栏状态项（含菜单）。
///
/// 必须在 AppKit 主线程调用（`MainThreadMarker` 能拿到）；重复调用不重复创建。
/// 在错误的线程调用时静默跳过：Dock 回退默认图标、菜单栏无图标，不会崩。
pub fn install() {
    #[cfg(target_os = "macos")]
    platform::install();
}

/// 取走菜单里点过的动作（swap 清零）。跨平台可用，非 macOS 恒为空。
pub fn take_actions() -> TrayActions {
    TrayActions {
        open_main: OPEN_MAIN.swap(false, Ordering::SeqCst),
        show_float: SHOW_FLOAT.swap(false, Ordering::SeqCst),
        quit: QUIT.swap(false, Ordering::SeqCst),
    }
}

/// 菜单里有动作在等 `take_actions`（只读不清零）。
///
/// 后台线程用它决定要不要唤醒 UI 循环：菜单回调只置标志位，空闲时没有别的事件会唤醒
/// `App::update`，不补这一下托盘菜单点了没反应。
pub fn has_pending() -> bool {
    OPEN_MAIN.load(Ordering::SeqCst)
        || SHOW_FLOAT.load(Ordering::SeqCst)
        || QUIT.load(Ordering::SeqCst)
}

/// 更新菜单栏图标 tooltip（例如 `"qs-todo · 3 条待办"`）。
///
/// 可选：由 UI 循环在快照变化时调用；非主线程调用直接忽略。
pub fn set_tooltip(text: &str) {
    #[cfg(target_os = "macos")]
    platform::set_tooltip(text);
    #[cfg(not(target_os = "macos"))]
    let _ = text;
}

/// 品牌图标位图（1024×1024），供 `cpui::Options::icon`（Windows / Linux 任务栏图标）使用。
///
/// 解码失败返回 `None`（正常构建不会失败；素材是仓库内 PNG）。
pub fn app_icon() -> Option<cpui::Bitmap> {
    cpui::Bitmap::from_png(APP_ICON_PNG).ok()
}

#[cfg(target_os = "macos")]
mod platform {
    use std::cell::RefCell;
    use std::sync::atomic::Ordering;

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AnyThread, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSApplicationDidBecomeActiveNotification,
        NSApplicationDidFinishLaunchingNotification, NSImage, NSMenu, NSMenuItem, NSStatusBar,
        NSStatusItem, NSVariableStatusItemLength,
    };
    use objc2_foundation::{
        MainThreadMarker, NSData, NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol,
        NSSize, NSString, ns_string,
    };

    use super::{APP_ICON_PNG, OPEN_MAIN, QUIT, SHOW_FLOAT, TRAY_ICON_PNG, TRAY_ICON_POINTS};

    thread_local! {
        // AppKit 对象不是 Send/Sync，用 thread_local 而不是 static 保存它们；
        // install 只在主线程跑，所以这些都在主线程创建、读取、Release。
        static STATUS_ITEM: RefCell<Option<Retained<NSStatusItem>>> = const { RefCell::new(None) };
        static STATUS_MENU: RefCell<Option<Retained<NSMenu>>> = const { RefCell::new(None) };
        // NSMenuItem 的 target 是弱引用，必须自己保活，否则菜单点了没反应（或野指针）。
        static ACTION_TARGET: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
    }

    define_class!(
        // SAFETY: NSObject 没有子类化要求；QSTrayTarget 不实现 Drop。
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "QSTrayTarget"]
        struct TrayTarget;

        // SAFETY: NSObjectProtocol 没有额外安全要求。
        unsafe impl NSObjectProtocol for TrayTarget {}

        impl TrayTarget {
            #[unsafe(method(openMain:))]
            fn open_main(&self, _sender: Option<&AnyObject>) {
                OPEN_MAIN.store(true, Ordering::SeqCst);
            }

            #[unsafe(method(toggleFloat:))]
            fn toggle_float(&self, _sender: Option<&AnyObject>) {
                SHOW_FLOAT.store(true, Ordering::SeqCst);
            }

            #[unsafe(method(quit:))]
            fn quit(&self, _sender: Option<&AnyObject>) {
                QUIT.store(true, Ordering::SeqCst);
            }

            /// app 完成启动后补设一次 Dock 图标。
            ///
            /// macOS 在 app 从「无激活策略」切成 Regular（winit 开窗时）会用 LaunchServices
            /// 的默认 exec 图标覆盖 `applicationIconImage`；install 调得早（首帧之前）就会中招。
            /// 这里在 didFinishLaunching 再刷一次，保证 Dock 一定是品牌图。
            #[unsafe(method(reapplyIcon:))]
            fn reapply_icon(&self, _notification: &NSNotification) {
                apply_dock_icon(self.mtm());
            }
        }
    );

    impl TrayTarget {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(());
            // SAFETY: 继承 NSObject 的 init，没有额外前置条件。
            unsafe { msg_send![super(this), init] }
        }
    }

    /// 把内嵌的 1024 品牌图设成 Dock / 应用图标（对非 .app bundle 的裸二进制也生效）。
    fn apply_dock_icon(mtm: MainThreadMarker) {
        let icon_data = NSData::with_bytes(APP_ICON_PNG);
        if let Some(icon) = NSImage::initWithData(NSImage::alloc(), &icon_data) {
            // SAFETY: 主线程；NSApplication 已由调用方确保初始化。
            unsafe { NSApplication::sharedApplication(mtm).setApplicationIconImage(Some(&icon)) };
        }
    }

    pub(super) fn install() {
        let Some(mtm) = MainThreadMarker::new() else {
            // AppKit 只能在主线程碰，放错线程就不装（不 panic，避免 debug 构建直接崩）。
            return;
        };
        if STATUS_ITEM.with(|slot| slot.borrow().is_some()) {
            return; // 幂等：已经装过。
        }
        install_on_main_thread(mtm);
    }

    fn install_on_main_thread(mtm: MainThreadMarker) {
        // 1) Dock 图标：对非 .app bundle 的 target/debug/qs-app 同样生效。
        apply_dock_icon(mtm);

        // 2) 菜单栏状态项：可变长度，右侧图标。
        let status_item =
            NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(button) = status_item.button(mtm) {
            let tray_data = NSData::with_bytes(TRAY_ICON_PNG);
            if let Some(tray) = NSImage::initWithData(NSImage::alloc(), &tray_data) {
                tray.setSize(NSSize::new(TRAY_ICON_POINTS, TRAY_ICON_POINTS));
                tray.setTemplate(true); // 模板图：菜单栏自动按明暗主题反色
                button.setImage(Some(&tray));
            }
            button.setToolTip(Some(ns_string!("qs-todo")));
        }

        // 3) 下拉菜单：动作 target 只写原子标志。
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), ns_string!("qs-todo"));
        let target = TrayTarget::new(mtm);
        // SAFETY: TrayTarget 是 NSObject 子类，可以安全地当作泛型 AnyObject 持有。
        // SAFETY: TrayTarget 是 NSObject 子类，转成 AnyObject 只是抹掉具体类型。
        let target: Retained<AnyObject> = unsafe { Retained::cast_unchecked(target) };

        // app 完成启动 / 变成活跃后再各补一次 Dock 图标。
        //
        // 裸二进制启动时 LaunchServices 会在 app 切成 Regular（winit 的 didFinishLaunching 里）时
        // 把 Dock 图标重置成默认 exec 图；didFinishLaunching 通知与 winit delegate 的先后顺序不保证，
        // 所以再挂一个 DidBecomeActive（一定在启动完成、窗口出现之后）。
        // SAFETY: selector 是本类实现的方法；target 由 ACTION_TARGET 保活到进程退出。
        unsafe {
            let center = NSNotificationCenter::defaultCenter();
            for name in [
                NSApplicationDidFinishLaunchingNotification,
                NSApplicationDidBecomeActiveNotification,
            ] {
                center.addObserver_selector_name_object(
                    &target,
                    sel!(reapplyIcon:),
                    Some(name),
                    None,
                );
            }
        }

        for (title, selector, key_equivalent) in [
            ("打开主窗", sel!(openMain:), "o"),
            ("显示 / 隐藏悬浮窗", sel!(toggleFloat:), "f"),
        ] {
            // SAFETY: selector 是下面 define_class 里实现的合法 selector。
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(selector),
                    &NSString::from_str(key_equivalent),
                )
            };
            // SAFETY: target 下面会存进 ACTION_TARGET，比菜单项活得久。
            unsafe { item.setTarget(Some(&target)) };
            menu.addItem(&item);
        }

        menu.addItem(&NSMenuItem::separatorItem(mtm));
        // SAFETY: 同上面的菜单项。
        let quit_item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str("退出 qs-todo"),
                Some(sel!(quit:)),
                &NSString::from_str("q"),
            )
        };
        // SAFETY: 同上，target 由 ACTION_TARGET 保活。
        unsafe { quit_item.setTarget(Some(&target)) };
        menu.addItem(&quit_item);

        status_item.setMenu(Some(&menu));

        // 4) 保活：状态项 / 菜单 / target 都存到主线程 TLS，直到进程退出。
        STATUS_ITEM.with(|slot| *slot.borrow_mut() = Some(status_item));
        STATUS_MENU.with(|slot| *slot.borrow_mut() = Some(menu));
        ACTION_TARGET.with(|slot| *slot.borrow_mut() = Some(target));
    }

    pub(super) fn set_tooltip(text: &str) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        STATUS_ITEM.with(|slot| {
            if let Some(item) = slot.borrow().as_ref()
                && let Some(button) = item.button(mtm)
            {
                button.setToolTip(Some(&NSString::from_str(text)));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_actions_is_empty_without_clicks() {
        // 没有菜单点击时恒为空（AppKit 相关逻辑不在测试里跑）。
        assert!(take_actions().is_empty());
    }
}
