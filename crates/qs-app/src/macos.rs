//! macOS 原生集成：Dock 品牌图标。
//!
//! 0.3.0 起 cpui-desktop 提供菜单栏托盘（`Tray`），不再自建 NSStatusItem；
//! 这里只保留 cpui 尚未覆盖的 Dock 图标（`Options::icon` 在 macOS 只设窗口图标）。
//!
//! [`install`]：设置 Dock 图标，**必须在 AppKit 主线程**（winit 事件循环线程，
//! 即 `GuiApp::ui` 首帧里）调用，幂等；非 macOS 平台上它是 no-op。

/// Dock / .app 图标素材（1024×1024 彩色品牌图，`scripts/gen-app-icon.py` 生成）；
/// 设计稿在 `assets/icon-src/app-icon.svg`（squircle 蓝底 + 白勾）。
const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon.png");
/// 菜单栏彩色图标素材（18×18pt 画布 @2x = 36×36，与 Dock 同款蓝底白勾，同上脚本生成）；
/// 设计稿在 `assets/icon-src/app-icon.svg`。
const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray-icon.png");

/// 设置 Dock 图标（macOS；其它平台 no-op）。
pub fn install() {
    #[cfg(target_os = "macos")]
    platform::install();
}

/// 品牌图标位图（1024×1024），供 `cpui::Options::icon`（Windows / Linux 任务栏图标）使用。
///
/// 解码失败返回 `None`（正常构建不会失败；素材是仓库内 PNG）。
pub fn app_icon() -> Option<cpui::Bitmap> {
    cpui::Bitmap::from_png(APP_ICON_PNG).ok()
}

/// 菜单栏彩色品牌图位图（36×36），供 `cpui_desktop::Tray` 使用。
pub fn tray_icon() -> Option<cpui::Bitmap> {
    cpui::Bitmap::from_png(TRAY_ICON_PNG).ok()
}

#[cfg(target_os = "macos")]
mod platform {
    use std::cell::{Cell, RefCell};

    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AnyThread, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSApplicationDidBecomeActiveNotification,
        NSApplicationDidFinishLaunchingNotification, NSImage,
    };
    use objc2_foundation::{
        MainThreadMarker, NSData, NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol,
    };

    use super::APP_ICON_PNG;

    thread_local! {
        // AppKit 对象不是 Send/Sync，用 thread_local 保存；只在主线程创建/读取/Release。
        static OBSERVER: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
        static INSTALLED: Cell<bool> = const { Cell::new(false) };
    }

    define_class!(
        // SAFETY: NSObject 没有子类化要求；DockIconObserver 不实现 Drop。
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "QSDockIconObserver"]
        struct DockIconObserver;

        // SAFETY: NSObjectProtocol 没有额外安全要求。
        unsafe impl NSObjectProtocol for DockIconObserver {}

        impl DockIconObserver {
            /// app 完成启动 / 变成活跃后再补设一次 Dock 图标。
            ///
            /// macOS 在 app 从「无激活策略」切成 Regular（winit 开窗时）会用 LaunchServices
            /// 的默认 exec 图标覆盖 `applicationIconImage`；install 调得早（首帧之前）就会中招。
            /// 这里在两个通知后再刷一次，保证 Dock 一定是品牌图。
            #[unsafe(method(reapplyIcon:))]
            fn reapply_icon(&self, _notification: &NSNotification) {
                apply_dock_icon(self.mtm());
            }
        }
    );

    impl DockIconObserver {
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
        if INSTALLED.with(|flag| flag.replace(true)) {
            return; // 幂等：已经装过。
        }
        apply_dock_icon(mtm);

        let target = DockIconObserver::new(mtm);
        // SAFETY: DockIconObserver 是 NSObject 子类，转成 AnyObject 只是抹掉具体类型。
        let target: Retained<AnyObject> = unsafe { Retained::cast_unchecked(target) };
        // 裸二进制启动时 LaunchServices 会在 app 切成 Regular（winit 的 didFinishLaunching 里）
        // 把 Dock 图标重置成默认 exec 图；两个通知先后顺序不保证，所以各挂一次。
        // SAFETY: selector 是本类实现的方法；target 由 OBSERVER 保活到进程退出。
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
        OBSERVER.with(|slot| *slot.borrow_mut() = Some(target));
    }
}
