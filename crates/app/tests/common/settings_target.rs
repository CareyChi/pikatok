//! 通过已经排版的无障碍节点定位控件，不把常规组内的小标题高度当作常量。
use i_slint_core::{
    accessibility::AccessibleStringProperty,
    items::{AccessibleRole, ItemRc},
    window::WindowInner,
};
use slint::{ComponentHandle, LogicalPosition};

pub fn try_center(
    window: &impl ComponentHandle,
    role: AccessibleRole,
    label: &str,
) -> Option<LogicalPosition> {
    let mut stack = vec![ItemRc::new_root(
        WindowInner::from_pub(window.window()).component(),
    )];
    while let Some(item) = stack.pop() {
        let mut next = item.first_child();
        while let Some(child) = next {
            next = child.next_sibling();
            stack.push(child);
        }
        if item.is_visible()
            && item.accessible_role() == role
            && item
                .accessible_string_property(AccessibleStringProperty::Label)
                .as_deref()
                == Some(label)
        {
            let size = item.geometry();
            let pos = item.map_to_window(size.origin);
            return Some(LogicalPosition::new(
                pos.x + size.width() / 2.,
                pos.y + size.height() / 2.,
            ));
        }
    }
    None
}

pub fn center(window: &impl ComponentHandle, role: AccessibleRole, label: &str) -> LogicalPosition {
    try_center(window, role, label).unwrap_or_else(|| panic!("找不到控件：{label}"))
}
