#![allow(dead_code)]

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationSelectionItemPattern, TreeScope_Children,
    TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_SelectionItemPatternId,
    UIA_TabControlTypeId, UIA_TabItemControlTypeId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GA_ROOT, GetAncestor, GetSystemMetrics, HHOOK, MSLLHOOKSTRUCT, SM_CXDOUBLECLK,
    SM_CYDOUBLECLK, SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN,
    WindowFromPoint,
};
use windows::core::Interface;

use super::coordinator::TabCoordinator;
use super::owner::CoordinatorSlot;

static MOUSE_SLOT: CoordinatorSlot = CoordinatorSlot::new();
/// 防止双击连点短时间内堆积多个并发 UIA 探测线程
static DOUBLE_CLICK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// WH_MOUSE_LL 回调始终在安装钩子的单线程消息循环上执行，使用 thread_local + Cell
    /// 彻底消除热路径上的全局 Mutex 锁竞争。
    static LAST_LBUTTON_CLICK: Cell<Option<(Instant, POINT)>> = const { Cell::new(None) };
}

/// 卸载时等待在途回调退出的上限（超时则宁可泄漏也不 UAF）
const UNLOAD_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

pub struct TabMouseGuard {
    hook: HHOOK,
    _coordinator: Arc<TabCoordinator>,
}

impl TabMouseGuard {
    pub fn new(coordinator: Arc<TabCoordinator>) -> Result<Self, String> {
        // 槽位被占用意味着前一个钩子尚未卸载：必须显式失败，而不是静默复用同一个槽
        if !MOUSE_SLOT.install(&coordinator) {
            return Err("鼠标双击 LowLevel 钩子槽位已被占用（前一个钩子尚未卸载）".to_string());
        }

        unsafe {
            // 注意：这里绝不能用 `?` 提前返回——它会在注册失败时跳过 release_slot()
            let hook = match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_ll_proc), None, 0) {
                Ok(installed) if !installed.is_invalid() => installed,
                Ok(_) => {
                    Self::release_slot();
                    return Err("注册多标签页鼠标双击 LowLevel 钩子失败: 句柄无效".to_string());
                }
                Err(err) => {
                    Self::release_slot();
                    return Err(format!("注册多标签页鼠标双击 LowLevel 钩子失败: {}", err));
                }
            };

            Ok(Self {
                hook,
                _coordinator: coordinator,
            })
        }
    }

    /// 归还静态槽位（构造失败与正常卸载共用同一条路径）
    fn release_slot() {
        if !MOUSE_SLOT.release(UNLOAD_DRAIN_TIMEOUT) {
            crate::dialog::detector::log_debug(
                "TAB_MOUSE: 卸载时有回调仍在执行，已按安全优先故意保留引用",
            );
        }
    }
}

impl Drop for TabMouseGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.hook.is_invalid() {
                let _ = UnhookWindowsHookEx(self.hook);
            }
        }
        // 先摘指针再等在途回调归零，最后才释放唯一那份所有权（报告 R-04）
        Self::release_slot();
    }
}

unsafe extern "system" fn mouse_ll_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam.0 == WM_LBUTTONDOWN as usize {
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        let pt = info.pt;

        let now = Instant::now();
        let is_double_click = LAST_LBUTTON_CLICK.with(|slot| {
            if let Some((last_time, last_pt)) = slot.get() {
                let elapsed = now.duration_since(last_time);
                let double_click_time = unsafe { GetDoubleClickTime() };
                let max_dx = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) };
                let max_dy = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) };

                let dx = (pt.x - last_pt.x).abs();
                let dy = (pt.y - last_pt.y).abs();

                if elapsed <= Duration::from_millis(double_click_time as u64)
                    && dx <= max_dx
                    && dy <= max_dy
                {
                    slot.set(None); // 触发双击后复位，防止连击
                    return true;
                }
            }
            slot.set(Some((now, pt)));
            false
        });

        // 严格遵守 WH_MOUSE_LL 微秒级返回约束：不在此回调里调用 WindowFromPoint /
        // GetAncestor / 跨进程 GetClassNameW，统统移交异步工作线程处理。
        if is_double_click && !DOUBLE_CLICK_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            if let Some(coordinator) = MOUSE_SLOT.borrow() {
                let coordinator_clone = coordinator.to_owned();
                let spawn_res = thread::Builder::new()
                    .name("WindPath-TabDoubleClick".to_string())
                    .spawn(move || {
                        struct ResetFlag;
                        impl Drop for ResetFlag {
                            fn drop(&mut self) {
                                DOUBLE_CLICK_IN_FLIGHT.store(false, Ordering::SeqCst);
                            }
                        }
                        let _reset = ResetFlag;

                        let cfg = coordinator_clone.get_config();
                        if !cfg.enabled || !cfg.double_click_to_duplicate {
                            return;
                        }

                        let target_wnd = unsafe { WindowFromPoint(pt) };
                        let root_wnd = unsafe { GetAncestor(target_wnd, GA_ROOT) };
                        if !TabCoordinator::is_explorer_window(root_wnd) {
                            return;
                        }

                        // 校验坐标是否落在 TabItem 主体区域，并提取目标 Tab 标题和序号
                        if let Some((tab_title, tab_index)) = find_tab_item_at_point(root_wnd, pt) {
                            coordinator_clone.duplicate_tab(
                                root_wnd,
                                Some(&tab_title),
                                Some(tab_index),
                            );
                        }
                    });
                if spawn_res.is_err() {
                    DOUBLE_CLICK_IN_FLIGHT.store(false, Ordering::SeqCst);
                }
            } else {
                DOUBLE_CLICK_IN_FLIGHT.store(false, Ordering::SeqCst);
            }
        }
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 检查指定的屏幕坐标 (pt) 是否落在指定 Explorer 窗口内的某一个 TabItem 标签主体区域
/// 若命中，返回 (Tab 标题, Tab 索引序号) 并主动激活该 Tab
fn find_tab_item_at_point(root_hwnd: HWND, pt: POINT) -> Option<(String, usize)> {
    if root_hwnd.0.is_null() {
        return None;
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let uia: Result<IUIAutomation, _> =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
        let uia = match uia {
            Ok(u) => u,
            Err(_) => return None,
        };

        // 1. 优先超速路径：通过 ElementFromPoint 纳秒级直接命中被点击的元素或其父 TabItem
        if let Ok(elem) = uia.ElementFromPoint(pt) {
            let mut curr = elem;
            for _ in 0..4 {
                if let Ok(ctrl_type) = curr.CurrentControlType()
                    && ctrl_type == UIA_TabItemControlTypeId
                    && let Ok(rect) = curr.CurrentBoundingRectangle()
                {
                    // 排除右侧关闭按钮区域（约 34px 宽度）
                    if pt.x <= (rect.right - 34) {
                        let title = curr
                            .CurrentName()
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        if let Ok(pattern) = curr.GetCurrentPattern(UIA_SelectionItemPatternId)
                            && let Ok(sel) = pattern.cast::<IUIAutomationSelectionItemPattern>()
                        {
                            let _ = sel.Select();
                        }
                        return Some((title, 0));
                    }
                }
                if let Ok(walker) = uia.RawViewWalker() {
                    if let Ok(parent) = walker.GetParentElement(&curr) {
                        curr = parent;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
        }

        // 2. 兜底路径：优先限制在 TabControl 容器子树，避免从根窗口无节制遍历上万节点
        let root_elem = match uia.ElementFromHandle(root_hwnd) {
            Ok(e) => e,
            Err(_) => return None,
        };

        // 尝试快速定位标签栏容器控件 (TabControl)
        let var_tab_ctrl = VARIANT::from(UIA_TabControlTypeId.0);
        let cond_tab_ctrl = uia
            .CreatePropertyCondition(UIA_ControlTypePropertyId, &var_tab_ctrl)
            .ok();

        let search_root = if let Some(ref cond) = cond_tab_ctrl {
            root_elem
                .FindFirst(TreeScope_Descendants, cond)
                .unwrap_or_else(|_| root_elem.clone())
        } else {
            root_elem.clone()
        };

        let var_type = VARIANT::from(UIA_TabItemControlTypeId.0);
        let cond_tab = match uia.CreatePropertyCondition(UIA_ControlTypePropertyId, &var_type) {
            Ok(c) => c,
            Err(_) => return None,
        };

        // 若成功锁定 TabControl，仅需直接枚举其子节点 (TreeScope_Children)；否则降级局部后代搜索
        let scope = if search_root == root_elem {
            TreeScope_Descendants
        } else {
            TreeScope_Children
        };

        if let Ok(tabs) = search_root.FindAll(scope, &cond_tab)
            && let Ok(count) = tabs.Length()
        {
            for i in 0..count {
                if let Ok(tab) = tabs.GetElement(i)
                    && let Ok(rect) = tab.CurrentBoundingRectangle()
                    && pt.x >= rect.left
                    && pt.x <= rect.right
                    && pt.y >= rect.top
                    && pt.y <= rect.bottom
                    && pt.x <= (rect.right - 34)
                {
                    let title = tab.CurrentName().map(|n| n.to_string()).unwrap_or_default();
                    if let Ok(pattern) = tab.GetCurrentPattern(UIA_SelectionItemPatternId)
                        && let Ok(sel) = pattern.cast::<IUIAutomationSelectionItemPattern>()
                    {
                        let _ = sel.Select();
                    }
                    return Some((title, i as usize));
                }
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tab::ShellComManager;

    /// P2-01：鼠标钩子槽位被占用时构造必须显式失败，
    /// 且失败不得破坏占用者；释放后仍可重新安装。
    #[test]
    fn test_mouse_guard_rejects_occupied_slot_without_disturbing_owner() {
        let coordinator = Arc::new(TabCoordinator::new(Arc::new(ShellComManager::new())));

        assert!(MOUSE_SLOT.install(&coordinator), "首次安装必须成功");
        let rejected = TabMouseGuard::new(coordinator.clone());
        assert!(rejected.is_err(), "槽位被占用时构造必须返回 Err");
        assert_eq!(MOUSE_SLOT.in_flight(), 0);
        assert!(MOUSE_SLOT.release(UNLOAD_DRAIN_TIMEOUT));

        assert!(MOUSE_SLOT.install(&coordinator));
        assert!(MOUSE_SLOT.release(UNLOAD_DRAIN_TIMEOUT));
    }
}
