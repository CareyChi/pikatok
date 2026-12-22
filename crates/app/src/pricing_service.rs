//! 价格重算服务：串行合并请求，按批次报告进度。

use std::{
    io,
    path::PathBuf,
    thread::{self, JoinHandle},
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use model::WriteRequest;
use store::ChangeSignal;

use crate::{bridge::main_window::views::SharedSettings, pricing_sync::sync_price_sources};

/// 复制价格确认信号，并把全部原信号继续转发；可与账户信号分流串联。
/// 应在启动同步完成后接入，且重算服务须是运行期间唯一的价格同步调用方。
pub fn split_pricing_signals(
    signals: Receiver<ChangeSignal>,
) -> io::Result<(Receiver<ChangeSignal>, Receiver<ChangeSignal>)> {
    let (forward, forwarded) = unbounded();
    let (confirm, confirmations) = unbounded();
    thread::Builder::new()
        .name("pikatok-pricing-signals".into())
        .spawn(move || {
            for signal in signals {
                let confirmation = match signal {
                    ChangeSignal::PricerApplied => Some(ChangeSignal::PricerApplied),
                    ChangeSignal::Repriced => Some(ChangeSignal::Repriced),
                    _ => None,
                };
                if let Some(confirmation) = confirmation {
                    let _ = confirm.send(confirmation);
                }
                let _ = forward.send(signal);
            }
        })?;
    Ok((forwarded, confirmations))
}

#[derive(Debug, thiserror::Error)]
pub enum PricingServiceError {
    #[error("价格重算服务已关闭")]
    Closed,
    #[error("无法启动价格重算线程: {0}")]
    Spawn(#[source] io::Error),
    #[error("价格重算线程发生 panic")]
    Panicked,
}

pub struct PricingServiceConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub writer: Sender<WriteRequest>,
    /// 来自 [`split_pricing_signals`] 的确认通道。
    pub confirmations: Receiver<ChangeSignal>,
    /// 在服务线程调用；数字为已确认和总批次数。
    pub on_progress: Box<dyn FnMut(u64, u64) + Send>,
    /// 在服务线程调用；界面更新须转发到界面线程。
    pub on_finished: Box<dyn FnMut(Result<(), String>) + Send>,
}

enum Message {
    Reprice,
    SetPeakPricing(bool),
    Stop,
}

/// 不持有写线程发送端，可供界面触发器持有。
#[derive(Clone)]
pub struct PricingControl(Sender<Message>);

impl PricingControl {
    pub fn request_reprice(&self) -> Result<(), PricingServiceError> {
        self.0
            .send(Message::Reprice)
            .map_err(|_| PricingServiceError::Closed)
    }
}

pub struct PricingService {
    pub control: PricingControl,
    thread: JoinHandle<()>,
    pub sources: Option<crate::price_sources::SourceService>,
}

impl PricingService {
    /// 接至主窗口的共享设置。按实际变化触发；采用已提交的内存值，
    /// 不依赖后台设置保存线程何时写到磁盘。
    pub fn bind_settings(&self, shared: &SharedSettings) {
        let previous = std::cell::Cell::new(shared.get().pricing.peak_pricing);
        let control = self.control.clone();
        let source = self.sources.as_ref().map(|service| service.control.clone());
        shared.on_change(move |settings| {
            if let Some(source) = &source {
                source.set_refresh_minutes(settings.pricing.refresh_minutes);
            }
            let enabled = settings.pricing.peak_pricing;
            if previous.replace(enabled) != enabled
                && control.0.send(Message::SetPeakPricing(enabled)).is_err()
            {
                eprintln!("更新峰谷计价失败：价格重算服务已关闭");
            }
        });
    }

    /// 完成已提交的重算后退出，释放写请求发送端；须在写线程 join 前调用。
    pub fn stop(self) -> Result<(), PricingServiceError> {
        drop(self.sources);
        let _ = self.control.0.send(Message::Stop);
        self.thread
            .join()
            .map_err(|_| PricingServiceError::Panicked)
    }
}

pub fn spawn_pricing_service(
    mut config: PricingServiceConfig,
) -> Result<PricingService, PricingServiceError> {
    let (sender, messages) = unbounded();
    let thread = thread::Builder::new()
        .name("pikatok-pricing-service".into())
        .spawn(move || {
            let mut peak_pricing = None;
            while let Ok(message) = messages.recv() {
                match message {
                    Message::Stop => break,
                    Message::SetPeakPricing(value) => peak_pricing = Some(value),
                    Message::Reprice => {}
                }
                // 已排队的多个请求合并；停止消息之前的请求仍执行。
                let mut stop = false;
                while let Ok(message) = messages.try_recv() {
                    match message {
                        Message::Stop => {
                            stop = true;
                            break;
                        }
                        Message::SetPeakPricing(value) => peak_pricing = Some(value),
                        Message::Reprice => {}
                    }
                }
                let result = sync_price_sources(
                    &config.data_dir,
                    &config.db_path,
                    &config.writer,
                    &config.confirmations,
                    false,
                    peak_pricing,
                    &mut config.on_progress,
                )
                .map_err(|error| error.to_string())
                .and_then(|report| {
                    let mut errors: Vec<String> = [report.override_error, report.update_error]
                        .into_iter()
                        .flatten()
                        .map(|error| error.to_string())
                        .collect();
                    errors.extend(
                        report
                            .plugin_price_errors
                            .into_iter()
                            .map(|(id, error)| format!("插件 {id} 的价格表无效：{error}")),
                    );
                    if errors.is_empty() {
                        Ok(())
                    } else {
                        Err(errors.join("；"))
                    }
                });
                (config.on_finished)(result);
                if stop {
                    break;
                }
            }
        })
        .map_err(PricingServiceError::Spawn)?;
    Ok(PricingService {
        control: PricingControl(sender),
        sources: None,
        thread,
    })
}
