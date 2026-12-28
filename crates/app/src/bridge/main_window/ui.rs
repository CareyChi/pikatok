//! 主窗口与电量面板的 Slint 类型。视图模块与程序入口共用这一份生成结果。
//!
//! 全局对象须在 `main.slint` 中导出；结构体与枚举经全局对象的属性或回调引用后自动可见。
//! `RefreshData` 例外：`main.slint` 间接引入了它的定义文件，Rust 侧从该文件直接引入，
//! 以免改动 `main.slint`。

slint::slint! {
    #[edition = "1.19"]
    import { PanelWindow } from "../../../ui/panel.slint";
    import {
        AboutData,
        AccountsData,
        AlertsData,
        AppearanceData,
        CalendarDayCell,
        ClientBarData,
        ClientItem,
        CurrencyData,
        DateRangeData,
        DeveloperData,
        LedgerData,
        SessionData,
        MainView,
        MainWindow,
        OverviewData,
        PluginsData,
        PricingData,
        ProfilesData,
        RangePreset,
        ResizeEdge,
        RangeBar,
        SelectPopupData,
        StartupData,
        StorageData,
        Theme,
        ThemeMode,
        UpdateNoticeData,
    } from "../../../ui/main.slint";
    import { RefreshData } from "../../../ui/views/settings/refresh.slint";
    import { PluginIcons } from "../../../ui/widgets/plugin_icons.slint";
    import { HeatCell, HeatMonth, HeatmapData } from "../../../ui/widgets/heatmap.slint";
    export {
        AboutData,
        AccountsData,
        AlertsData,
        AppearanceData,
        CalendarDayCell,
        ClientBarData,
        ClientItem,
        CurrencyData,
        DateRangeData,
        DeveloperData,
        HeatCell,
        HeatMonth,
        HeatmapData,
        LedgerData,
        SessionData,
        MainView,
        MainWindow,
        OverviewData,
        PanelWindow,
        PluginIcons,
        PluginsData,
        PricingData,
        ProfilesData,
        RangePreset,
        ResizeEdge,
        RangeBar,
        RefreshData,
        SelectPopupData,
        StartupData,
        StorageData,
        Theme,
        ThemeMode,
        UpdateNoticeData,
    }
}
