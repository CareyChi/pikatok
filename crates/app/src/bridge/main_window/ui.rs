//! 主窗口与电量面板的 Slint 类型。视图模块与程序入口共用这一份生成结果。
//!
//! 全局对象须在 `main.slint` 中导出；结构体与枚举经全局对象的属性或回调引用后自动可见。

slint::slint! {
    #[edition = "1.19"]
    import { PanelWindow } from "../../../ui/panel.slint";
    import {
        AboutData,
        AccountsData,
        AlertsData,
        AppearanceData,
        CurrencyData,
        LedgerData,
        MainView,
        MainWindow,
        OverviewData,
        PluginsData,
        PricingData,
        ProfilesData,
        QuotaData,
        RangePreset,
        ResizeEdge,
        RangeBar,
        SidebarData,
        SidebarItem,
        StartupData,
        StorageData,
        Theme,
        ThemeMode,
    } from "../../../ui/main.slint";
    export {
        AboutData,
        AccountsData,
        AlertsData,
        AppearanceData,
        CurrencyData,
        LedgerData,
        MainView,
        MainWindow,
        OverviewData,
        PanelWindow,
        PluginsData,
        PricingData,
        ProfilesData,
        QuotaData,
        RangePreset,
        ResizeEdge,
        RangeBar,
        SidebarData,
        SidebarItem,
        StartupData,
        StorageData,
        Theme,
        ThemeMode,
    }
}
