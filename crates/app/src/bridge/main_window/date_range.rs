//! 自定义时间范围浮层的月历格子、日期运算、时间解析、范围校验与装配（ui.md §4.1；dev-ui.md U26）。

use jiff::{
    ToSpan, Zoned,
    civil::{Date, DateTime},
};

/// 起止时间在组件属性与回调中的文本格式：本地时间，精确到分钟。
const LOCAL_MINUTE_FORMAT: &str = "%Y-%m-%d %H:%M";

/// 月历固定格数：6 行 × 7 列，周日起始。
pub const CALENDAR_CELLS: usize = 42;

/// 当前本机时间，舍去秒及以下。
pub fn now_local() -> DateTime {
    let now = Zoned::now().datetime();
    now.date().at(now.hour(), now.minute(), 0, 0)
}

/// 解析 `"YYYY-MM-DD HH:MM"`。
pub fn parse_local_minute(text: &str) -> Option<DateTime> {
    DateTime::strptime(LOCAL_MINUTE_FORMAT, text).ok()
}

/// 格式化为 `"YYYY-MM-DD HH:MM"`。
pub fn format_local_minute(value: DateTime) -> String {
    value.strftime(LOCAL_MINUTE_FORMAT).to_string()
}

/// 解析输入框里的 `时:分`：时为 1 到 2 位且不超过 23，分为 2 位且不超过 59。
pub fn parse_time(text: &str) -> Option<(i8, i8)> {
    let (hour, minute) = text.trim().split_once(':')?;
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if !(1..=2).contains(&hour.len()) || minute.len() != 2 || !digits(hour) || !digits(minute) {
        return None;
    }
    let (hour, minute) = (hour.parse().ok()?, minute.parse().ok()?);
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

/// 开始与结束都合法且开始早于结束时返回起止；`end_now` 时终点为 `now`，忽略结束端输入。
pub fn validate_range(
    start: Date,
    start_time: &str,
    end: Date,
    end_time: &str,
    end_now: bool,
    now: DateTime,
) -> Option<(DateTime, DateTime)> {
    let at = |date: Date, time: &str| {
        let (hour, minute) = parse_time(time)?;
        Some(date.at(hour, minute, 0, 0))
    };
    let start = at(start, start_time)?;
    let end = if end_now { now } else { at(end, end_time)? };
    (start < end).then_some((start, end))
}

/// 月历的一格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarDay {
    pub date: Date,
    pub in_month: bool,
    /// 不可选（晚于今天，或编辑结束端时早于开始日期）。
    pub disabled: bool,
    pub is_start: bool,
    pub is_end: bool,
    /// 严格介于起止两端之间。
    pub in_range: bool,
}

/// 月历左上角的日期：`month`（某月首日）所在周的周日。
fn grid_start(month: Date) -> Date {
    month.saturating_sub(i64::from(month.weekday().to_sunday_zero_offset()).days())
}

/// 生成 `month`（某月首日）的月历格子。
pub fn calendar(month: Date, today: Date, start: Date, end: Date) -> Vec<CalendarDay> {
    grid_start(month)
        .series(1.day())
        .take(CALENDAR_CELLS)
        .map(|date| CalendarDay {
            date,
            in_month: date.first_of_month() == month,
            disabled: date > today,
            is_start: date == start,
            is_end: date == end,
            in_range: start < date && date < end,
        })
        .collect()
}

/// 浮层打开期间的草稿。
#[derive(Debug, Clone)]
pub struct DateRangeState {
    /// 月历展示月份的首日。
    month: Date,
    start: Date,
    start_time: String,
    end: Date,
    end_time: String,
    end_now: bool,
    editing_end: bool,
}

/// 推送给 `DateRangeData` 的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DateRangeView {
    pub month_title: String,
    pub days: Vec<CalendarDay>,
    pub start_date: String,
    pub start_time: String,
    pub start_time_valid: bool,
    pub end_date: String,
    pub end_time: String,
    pub end_time_valid: bool,
    pub end_now: bool,
    pub editing_end: bool,
    /// 可确定时的起止文本。
    pub resolved: Option<(String, String)>,
}

impl DateRangeState {
    /// 没有初始范围时的草稿：今天零点到现在。
    pub fn new(now: DateTime) -> Self {
        let mut state = Self {
            month: now.date().first_of_month(),
            start: now.date(),
            start_time: String::new(),
            end: now.date(),
            end_time: String::new(),
            end_now: false,
            editing_end: false,
        };
        state.open("", "", false, now);
        state
    }

    /// 打开浮层：用组件的初始值重置草稿，空串取今天零点与现在。
    pub fn open(&mut self, start: &str, end: &str, end_now: bool, now: DateTime) {
        let start = parse_local_minute(start).unwrap_or_else(|| now.date().at(0, 0, 0, 0));
        let end = if end_now {
            now
        } else {
            parse_local_minute(end).unwrap_or(now)
        };
        self.month = start.date().first_of_month();
        self.start = start.date();
        self.start_time = format_time(start);
        self.end = end.date();
        self.end_time = format_time(end);
        self.end_now = end_now;
        self.editing_end = false;
    }

    pub fn shift_month(&mut self, delta: i32) {
        self.month = self.month.saturating_add(delta.months()).first_of_month();
    }

    /// 点选月历第 `cell` 格，设置正在编辑的一端；设完开始自动转到结束。
    pub fn select_day(&mut self, cell: usize, now: DateTime) {
        let Some(date) = grid_start(self.month).series(1.day()).nth(cell) else {
            return;
        };
        if date > now.date() {
            return;
        }
        if self.editing_end {
            if date < self.start {
                return;
            }
            self.month = date.first_of_month();
            self.end = date;
        } else {
            self.month = date.first_of_month();
            self.start = date;
            if !self.end_now && self.start > self.end {
                self.end = self.start;
            }
            self.editing_end = !self.end_now;
        }
    }

    pub fn set_editing_end(&mut self, editing_end: bool) {
        self.editing_end = editing_end && !self.end_now;
    }

    pub fn edit_start_time(&mut self, text: &str) {
        text.clone_into(&mut self.start_time);
    }

    pub fn edit_end_time(&mut self, text: &str) {
        text.clone_into(&mut self.end_time);
    }

    /// 切换“结束时间为现在”；取消勾选后结束端停在勾选时显示的时刻。
    pub fn set_end_now(&mut self, end_now: bool, now: DateTime) {
        self.end_now = end_now;
        if end_now {
            self.end = now.date();
            self.end_time = format_time(now);
            self.editing_end = false;
        }
    }

    pub fn view(&self, now: DateTime) -> DateRangeView {
        let (end, end_time) = if self.end_now {
            (now.date(), format_time(now))
        } else {
            (self.end, self.end_time.clone())
        };
        let resolved = validate_range(
            self.start,
            &self.start_time,
            end,
            &end_time,
            self.end_now,
            now,
        )
        .map(|(start, end)| (format_local_minute(start), format_local_minute(end)));
        let mut days = calendar(self.month, now.date(), self.start, end);
        if self.editing_end {
            for day in &mut days {
                if day.date < self.start {
                    day.disabled = true;
                }
            }
        }
        DateRangeView {
            month_title: crate::tr!("{}年{}月", self.month.year(), self.month.month()),
            days,
            start_date: self.start.to_string(),
            start_time: self.start_time.clone(),
            start_time_valid: parse_time(&self.start_time).is_some(),
            end_date: end.to_string(),
            end_time_valid: parse_time(&end_time).is_some(),
            end_time,
            end_now: self.end_now,
            editing_end: self.editing_end,
            resolved,
        }
    }
}

fn format_time(value: DateTime) -> String {
    value.strftime("%H:%M").to_string()
}

/// 装配 `DateRangeData`：`app::wire_date_range!(&window, app::bridge::main_window::ui)`。
///
/// 第二个参数是导出了 `DateRangeData` 与 `CalendarDayCell` 的 Slint 生成模块路径。
#[macro_export]
macro_rules! wire_date_range {
    ($window:expr, $($ui:tt)+) => {{
        use ::slint::{ComponentHandle as _, Model as _};
        use $($ui)+::{CalendarDayCell, DateRangeData};
        use $crate::bridge::main_window::date_range::{
            CALENDAR_CELLS, DateRangeState, now_local,
        };

        let window = $window;
        let data = window.global::<DateRangeData>();
        // 只改行数据、不换模型：日期格不重建，键盘焦点得以保留
        let days = ::std::rc::Rc::new(::slint::VecModel::from(vec![
            CalendarDayCell::default();
            CALENDAR_CELLS
        ]));
        data.set_days(days.clone().into());

        let weak = window.as_weak();
        let state = ::std::cell::RefCell::new(DateRangeState::new(now_local()));
        let update = ::std::rc::Rc::new(
            move |change: &dyn Fn(&mut DateRangeState, ::jiff::civil::DateTime)| {
                let Some(window) = weak.upgrade() else {
                    return;
                };
                let now = now_local();
                let mut state = state.borrow_mut();
                change(&mut state, now);
                let view = state.view(now);

                for (row, day) in view.days.iter().enumerate() {
                    days.set_row_data(
                        row,
                        CalendarDayCell {
                            date: day.date.to_string().into(),
                            label: day.date.day().to_string().into(),
                            in_month: day.in_month,
                            disabled: day.disabled,
                            is_start: day.is_start,
                            is_end: day.is_end,
                            in_range: day.in_range,
                        },
                    );
                }
                let data = window.global::<DateRangeData>();
                data.set_month_title(view.month_title.into());
                data.set_start_date(view.start_date.into());
                data.set_start_time(view.start_time.into());
                data.set_start_time_valid(view.start_time_valid);
                data.set_end_date(view.end_date.into());
                data.set_end_time(view.end_time.into());
                data.set_end_time_valid(view.end_time_valid);
                data.set_end_now(view.end_now);
                data.set_editing_end(view.editing_end);
                data.set_can_apply(view.resolved.is_some());
                let (start, end) = view.resolved.unwrap_or_default();
                data.set_resolved_start(start.into());
                data.set_resolved_end(end.into());
            },
        );

        let push = update.clone();
        data.on_open(
            move |start: ::slint::SharedString, end: ::slint::SharedString, end_now| {
                push(&|state, now| state.open(&start, &end, end_now, now));
            },
        );
        let push = update.clone();
        data.on_shift_month(move |delta| push(&|state, _| state.shift_month(delta)));
        let push = update.clone();
        data.on_select_day(move |cell| {
            push(&|state, now| state.select_day(cell as usize, now));
        });
        let push = update.clone();
        data.on_set_editing_end(move |editing_end| {
            push(&|state, _| state.set_editing_end(editing_end));
        });
        let push = update.clone();
        data.on_start_time_edited(move |text: ::slint::SharedString| {
            push(&|state, _| state.edit_start_time(&text));
        });
        let push = update.clone();
        data.on_end_time_edited(move |text: ::slint::SharedString| {
            push(&|state, _| state.edit_end_time(&text));
        });
        let push = update.clone();
        data.on_end_now_toggled(move |end_now| {
            push(&|state, now| state.set_end_now(end_now, now));
        });
        data.on_refresh(move || update(&|_, _| {}));
    }};
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn at(text: &str) -> DateTime {
        parse_local_minute(text).unwrap()
    }

    /// 某月月历中指定日期所在的格子。
    fn cell(month: Date, day: Date) -> usize {
        calendar(month, day, day, day)
            .iter()
            .position(|cell| cell.date == day)
            .unwrap()
    }

    #[test]
    fn calendar_starts_on_sunday_and_spans_years() {
        // 2026-01-01 是周四，前补 2025-12-28 起的四天
        let days = calendar(
            date(2026, 1, 1),
            date(2026, 3, 1),
            date(2025, 12, 30),
            date(2026, 1, 3),
        );
        assert_eq!(days.len(), CALENDAR_CELLS);
        assert_eq!(days[0].date, date(2025, 12, 28));
        assert!(!days[0].in_month);
        assert_eq!(days[4].date, date(2026, 1, 1));
        assert!(days[4].in_month);
        assert_eq!(days[34].date, date(2026, 1, 31));
        assert!(!days[35].in_month);
        assert_eq!(days[41].date, date(2026, 2, 7));

        assert!(days[2].is_start && !days[2].in_range);
        assert!(days[3..6].iter().all(|day| day.in_range));
        assert!(days[6].is_end && !days[6].in_range);
        assert!(!days[7].in_range);
    }

    #[test]
    fn calendar_handles_leap_february() {
        let leap = calendar(
            date(2024, 2, 1),
            date(2024, 3, 10),
            date(2024, 2, 28),
            date(2024, 3, 1),
        );
        assert_eq!(leap[32].date, date(2024, 2, 29));
        assert!(leap[32].in_month && leap[32].in_range);
        assert_eq!(leap[33].date, date(2024, 3, 1));
        assert!(!leap[33].in_month && leap[33].is_end);

        // 2026-02-01 正好是周日
        let common = calendar(
            date(2026, 2, 1),
            date(2026, 3, 10),
            date(2026, 2, 1),
            date(2026, 2, 2),
        );
        assert_eq!(common[0].date, date(2026, 2, 1));
        assert_eq!(common[28].date, date(2026, 3, 1));
        assert!(!common[28].in_month);
    }

    #[test]
    fn future_days_are_disabled_and_cannot_be_selected() {
        let today = date(2026, 12, 9);
        let month = date(2026, 12, 1);
        for day in calendar(month, today, month, today) {
            assert_eq!(day.disabled, day.date > today);
        }

        let now = at("2026-12-09 14:30");
        let mut state = DateRangeState::new(now);
        state.select_day(cell(month, date(2026, 12, 10)), now);
        let view = state.view(now);
        assert_eq!(view.start_date, "2026-12-09");
        assert!(!view.editing_end);
    }

    #[test]
    fn time_input_boundaries() {
        assert_eq!(parse_time("0:00"), Some((0, 0)));
        assert_eq!(parse_time("9:05"), Some((9, 5)));
        assert_eq!(parse_time("23:59"), Some((23, 59)));
        assert_eq!(parse_time(" 08:30 "), Some((8, 30)));
        for invalid in [
            "", "24:00", "12:60", "12:5", ":30", "001:00", "-1:00", "12:00:00", "ab:cd", "1230",
        ] {
            assert_eq!(parse_time(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn range_needs_valid_times_and_start_before_end() {
        let now = at("2026-12-09 14:30");
        let day = now.date();
        let check = |start_time, end_time, end_now| {
            validate_range(day, start_time, day, end_time, end_now, now)
        };
        assert!(check("14:29", "14:30", false).is_some());
        assert!(check("14:30", "14:30", false).is_none());
        assert!(check("14:31", "14:30", false).is_none());
        assert!(check("25:00", "14:30", false).is_none());
        assert!(check("00:00", "14:99", false).is_none());
        assert!(validate_range(day, "00:00", date(2026, 12, 8), "23:59", false, now).is_none());

        // 终点为现在时忽略结束端输入
        assert_eq!(
            check("10:00", "invalid", true),
            Some((at("2026-12-09 10:00"), now))
        );
        assert!(check("14:30", "00:00", true).is_none());
    }

    #[test]
    fn selecting_start_moves_to_end_and_end_now_locks_it() {
        let now = at("2026-12-09 14:30");
        let month = date(2026, 12, 1);
        let mut state = DateRangeState::new(now);
        state.open("2026-12-01 00:00", "2026-12-05 18:00", false, now);

        state.select_day(cell(month, date(2026, 12, 3)), now);
        state.select_day(cell(month, date(2026, 12, 8)), now);
        let view = state.view(now);
        assert!(view.editing_end);
        assert_eq!(
            view.resolved,
            Some(("2026-12-03 00:00".into(), "2026-12-08 18:00".into()))
        );

        state.set_end_now(true, now);
        state.select_day(cell(month, date(2026, 12, 2)), now);
        // 终点随当前时刻
        let view = state.view(at("2026-12-10 09:15"));
        assert!(!view.editing_end);
        assert_eq!(view.end_date, "2026-12-10");
        assert_eq!(
            view.resolved,
            Some(("2026-12-02 00:00".into(), "2026-12-10 09:15".into()))
        );
    }

    #[test]
    fn month_paging_crosses_year() {
        let now = at("2026-01-15 12:00");
        let mut state = DateRangeState::new(now);
        state.shift_month(-1);
        assert_eq!(state.view(now).days[0].date, date(2025, 11, 30));
        state.shift_month(1);
        assert_eq!(state.view(now).days[0].date, date(2025, 12, 28));
    }

    #[test]
    fn editing_end_disables_days_before_start_and_allows_start_day() {
        let now = at("2026-12-09 14:30");
        let month = date(2026, 12, 1);
        let mut state = DateRangeState::new(now);
        state.open("2026-12-04 09:00", "2026-12-08 18:00", false, now);
        state.set_editing_end(true);

        let view = state.view(now);
        let day_disabled = |d: Date| {
            view.days
                .iter()
                .find(|cell| cell.date == d)
                .unwrap()
                .disabled
        };
        assert!(day_disabled(date(2026, 12, 3)));
        assert!(!day_disabled(date(2026, 12, 4)));
        assert!(!day_disabled(date(2026, 12, 9)));
        assert!(day_disabled(date(2026, 12, 10)));

        // 早于开始日期不可选
        state.select_day(cell(month, date(2026, 12, 3)), now);
        assert_eq!(state.view(now).end_date, "2026-12-08");

        // 同一天可选，结束时分不变
        state.select_day(cell(month, date(2026, 12, 4)), now);
        let view = state.view(now);
        assert_eq!(view.end_date, "2026-12-04");
        assert_eq!(view.end_time, "18:00");
        assert_eq!(
            view.resolved,
            Some(("2026-12-04 09:00".into(), "2026-12-04 18:00".into()))
        );
    }

    #[test]
    fn start_after_end_moves_end_to_start_keeping_end_time() {
        let now = at("2026-12-09 14:30");
        let month = date(2026, 12, 1);
        let mut state = DateRangeState::new(now);
        state.open("2026-12-02 09:00", "2026-12-05 18:30", false, now);

        state.select_day(cell(month, date(2026, 12, 7)), now);
        let view = state.view(now);
        assert_eq!(view.start_date, "2026-12-07");
        assert_eq!(view.end_date, "2026-12-07");
        assert_eq!(view.end_time, "18:30");
        assert!(view.editing_end);
        // 切换编辑端并改变开始日期后，月历 disabled 立即更新
        let prev = view
            .days
            .iter()
            .find(|c| c.date == date(2026, 12, 6))
            .unwrap();
        let same = view
            .days
            .iter()
            .find(|c| c.date == date(2026, 12, 7))
            .unwrap();
        assert!(prev.disabled);
        assert!(!same.disabled);

        // 开始须早于结束，否则确定不可用
        state.edit_start_time("19:00");
        assert!(state.view(now).resolved.is_none());
    }

    mod popup {
        use std::{
            cell::{Cell, RefCell},
            rc::Rc,
            time::Duration,
        };

        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        use slint::platform::{
            Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        };
        use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel, SharedString};

        slint::slint! {
            #[edition = "1.19"]
            import { Theme } from "../../../ui/theme.slint";
            import { FocusPolicy } from "../../../ui/widgets/focus_policy.slint";
            import {
                CalendarDayCell,
                CustomRangeButton,
                DateRangeData,
            } from "../../../ui/widgets/date_range_popup.slint";
            export { Theme, CalendarDayCell, DateRangeData }

            export component RangeHarness inherits Window {
                background: Theme.bg;
                out property <bool> popup-open: button.popup-open;
                in-out property <bool> tab-focus-enabled <=> FocusPolicy.tab_enabled;
                out property <int> main-releases: FocusPolicy.release_seq;
                callback applied <=> button.applied;

                // 与应用主窗口一样，收到全局指针回焦时由窗口按键层接管。
                changed main-releases => { main-keys.focus(); }
                main-keys := FocusScope {
                    button := CustomRangeButton {
                        x: 100px;
                        y: 40px;
                        width: 64px;
                        start: "2024-03-01 08:00";
                        end: "2024-03-05 18:00";
                    }
                }
            }
        }

        thread_local! {
            static CLOCK: Cell<u64> = const { Cell::new(0) };
        }

        struct Offscreen(Rc<MinimalSoftwareWindow>);

        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }

            fn duration_since_start(&self) -> Duration {
                Duration::from_millis(CLOCK.get())
            }
        }

        const BUTTON: (f32, f32) = (132.0, 52.0);
        const OUTSIDE: (f32, f32) = (700.0, 500.0);

        /// 月历第 `cell` 格的中心：按钮位置加浮层内边距、左栏、分隔线与月历表头。
        fn day_cell(cell: usize) -> (f32, f32) {
            (
                305.0 + (cell % 7) as f32 * 28.0 + 14.0,
                135.0 + (cell / 7) as f32 * 28.0 + 14.0,
            )
        }

        struct Screen {
            window: RangeHarness,
            adapter: Rc<MinimalSoftwareWindow>,
        }

        impl Screen {
            fn new() -> Self {
                let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
                slint::platform::set_platform(Box::new(Offscreen(adapter.clone())))
                    .expect("本线程尚未安装平台");
                let window = RangeHarness::new().unwrap();
                crate::wire_date_range!(&window, self);
                adapter.set_size(PhysicalSize::new(960, 600));
                window.show().unwrap();
                let screen = Self { window, adapter };
                screen.render();
                screen
            }

            /// 条件元素、定时器与 `changed` 回调在渲染前后生效。
            fn render(&self) -> Vec<Rgb8Pixel> {
                slint::platform::update_timers_and_animations();
                let mut buffer = vec![Rgb8Pixel::default(); 960 * 600];
                self.adapter.request_redraw();
                self.adapter.draw_if_needed(|renderer| {
                    renderer.render(&mut buffer, 960);
                });
                slint::platform::update_timers_and_animations();
                buffer
            }

            fn advance(&self, millis: u64) {
                CLOCK.set(CLOCK.get() + millis);
                self.render();
            }

            fn pixel(&self, x: usize, y: usize) -> Rgb8Pixel {
                self.render()[y * 960 + x]
            }

            fn capture(&self, label: &str) {
                let Some(path) = std::env::var_os("PIKATOK_MOTION_EVIDENCE") else {
                    return;
                };
                let dir = std::path::PathBuf::from(path);
                std::fs::create_dir_all(&dir).unwrap();
                let mut bytes = b"P6\n960 600\n255\n".to_vec();
                for p in self.render() {
                    bytes.extend([p.r, p.g, p.b]);
                }
                std::fs::write(dir.join(format!("popup-{label}.ppm")), bytes).unwrap();
            }

            fn pointer(&self, (x, y): (f32, f32)) {
                self.window
                    .window()
                    .dispatch_event(WindowEvent::PointerMoved {
                        position: LogicalPosition::new(x, y),
                    });
                self.render();
            }

            fn click(&self, (x, y): (f32, f32)) {
                self.pointer((x, y));
                let position = LogicalPosition::new(x, y);
                let button = PointerEventButton::Left;
                let window = self.window.window();
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
                window.dispatch_event(WindowEvent::PointerReleased { position, button });
                self.render();
            }

            fn key(&self, key: impl Into<SharedString>) {
                let text = key.into();
                let window = self.window.window();
                window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                window.dispatch_event(WindowEvent::KeyReleased { text });
                self.render();
            }

            fn open(&self) -> bool {
                self.window.get_popup_open()
            }
        }

        #[test]
        fn hover_opens_and_leaving_closes() {
            let screen = Screen::new();
            let (bg, surface) = (screen.pixel(700, 500), Rgb8Pixel::new(255, 255, 255));

            screen.pointer(BUTTON);
            assert!(screen.open());
            // 展开过渡尚未走完时下部还是底色
            screen.advance(2);
            assert_eq!(screen.pixel(108, 250), bg);
            for n in 1..=4 {
                screen.advance(30);
                screen.capture(&format!("enter-{n}"));
            }
            screen.advance(110);
            assert_eq!(screen.pixel(108, 250), surface);
            // 按钮与浮层的接缝没有边线，浮层之外不遮挡
            assert_eq!(screen.pixel(110, 63), surface);
            assert_eq!(screen.pixel(700, 500), bg);

            screen.pointer((150.0, 50.0));
            assert!(screen.open(), "在按钮上移动");
            screen.pointer((106.0, 200.0));
            assert!(screen.open(), "移入浮层");
            screen.pointer(day_cell(8));
            assert!(screen.open(), "移到日期格上");
            screen.pointer(OUTSIDE);
            screen.advance(79);
            assert!(screen.open(), "等待跨越按钮与浮层的指针");
            screen.advance(2);
            assert!(screen.open(), "对称收起尚在进行");
            for n in 1..=4 {
                screen.advance(40);
                screen.capture(&format!("exit-{n}"));
            }
            screen.advance(62);
            assert!(!screen.open(), "移开");

            // 展开后第一次移动就落在外面
            screen.pointer(BUTTON);
            assert!(screen.open());
            screen.pointer(OUTSIDE);
            screen.advance(81);
            screen.advance(221);
            assert!(!screen.open());
        }

        #[test]
        fn clicking_inside_does_not_pin_and_reentering_interrupts_close() {
            let screen = Screen::new();

            screen.pointer(BUTTON);
            screen.advance(2);
            screen.advance(240);
            screen.click((106.0, 200.0));
            screen.pointer(OUTSIDE);
            assert!(screen.open());
            screen.advance(90);
            screen.pointer(BUTTON);
            screen.advance(240);
            assert!(screen.open(), "回到按钮时反向展开");
            screen.pointer(OUTSIDE);
            screen.advance(81);
            screen.advance(221);
            assert!(!screen.open(), "点击内层后仍能自动关闭");

            // 关闭后可再次悬停展开
            screen.pointer(BUTTON);
            assert!(screen.open());
            screen.key(Key::Escape);
            assert!(!screen.open());
        }

        #[test]
        fn captured_popup_controls_wait_for_release_before_dismissing() {
            let screen = Screen::new();
            for (x, y) in [day_cell(14), (159., 141.), (120., 265.)] {
                screen.pointer(BUTTON);
                screen.advance(2);
                screen.advance(230);
                if y == 141. {
                    screen.click((x, y));
                }
                screen.pointer((x, y));
                screen
                    .window
                    .window()
                    .dispatch_event(WindowEvent::PointerPressed {
                        position: LogicalPosition::new(x, y),
                        button: PointerEventButton::Left,
                    });
                screen.pointer(OUTSIDE);
                screen.advance(600);
                assert!(screen.open(), "拖动中不收起：{x},{y}");
                screen
                    .window
                    .window()
                    .dispatch_event(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(OUTSIDE.0, OUTSIDE.1),
                        button: PointerEventButton::Left,
                    });
                screen.pointer(OUTSIDE);
                screen.advance(81);
                screen.advance(221);
                assert!(!screen.open(), "松手后从整体范围之外收起：{x},{y}");
            }
        }

        #[test]
        fn pointer_confirmation_and_cancel_keep_focus_in_the_popup() {
            let screen = Screen::new();
            let applied = Rc::new(Cell::new(0));
            let sink = applied.clone();
            screen
                .window
                .on_applied(move |_, _, _| sink.set(sink.get() + 1));

            let initial_releases = screen.window.get_main_releases();
            for (x, expected_applies) in [(256.0, 1), (185.0, 1)] {
                screen.pointer(BUTTON);
                screen.advance(2);
                screen.advance(240);
                assert!(screen.open());
                screen.click((x, 289.0));
                assert!(!screen.open(), "点按确定或取消都应关闭浮层");
                assert_eq!(applied.get(), expected_applies);
                assert_eq!(
                    screen.window.get_main_releases(),
                    initial_releases,
                    "浮层按钮按下后不应要求主窗口抢焦点"
                );
            }
        }

        #[test]
        fn picking_days_and_confirming_reports_the_range() {
            let screen = Screen::new();
            let applied = Rc::new(RefCell::new(Vec::new()));
            let sink = applied.clone();
            screen.window.on_applied(move |start, end, end_now| {
                sink.borrow_mut()
                    .push((start.to_string(), end.to_string(), end_now));
            });

            let open_ms = screen.window.global::<Theme>().get_motion_date_popup() as u64;
            screen.pointer(BUTTON);
            screen.advance(2);
            screen.advance(open_ms.max(240));
            screen.capture("open");
            // 2024-03 的月历从 02-25 起：第 14 格是 03-10，第 16 格是 03-12
            screen.click(day_cell(14));
            screen.capture("picking-end");
            screen.click(day_cell(16));
            screen.pointer((256.0, 289.0));
            screen.advance(130);
            screen.capture("confirm-hover");
            screen.pointer(OUTSIDE);
            assert!(screen.open(), "宽限期内仍能确认");

            // 默认关闭 Tab 遍历，不能用 Tab 加空格提交范围。
            assert!(!screen.window.get_tab_focus_enabled());
            screen.key(Key::Tab);
            screen.key(" ");
            assert!(screen.open(), "默认 Tab 不离开浮层的按键层");
            assert!(applied.borrow().is_empty());

            screen.window.set_tab_focus_enabled(true);
            // 开始日期、开始时间、结束日期、结束时间、复选框、取消、确定
            for _ in 0..7 {
                screen.key(Key::Tab);
            }
            screen.key(" ");
            assert!(!screen.open(), "打开 Tab 遍历后可用空格确定并关闭");
            assert_eq!(
                *applied.borrow(),
                [(
                    "2024-03-10 08:00".to_owned(),
                    "2024-03-12 18:00".to_owned(),
                    false
                )]
            );
        }
    }
}
