//! What a device tells the phone when it links.

use whatsapp_rust::{
    prelude::wa,
    wacore::store::{DevicePropsOverride, device::default_history_sync_config},
};

/// How far back a full sync asks for when an app keeps everything. Phones seem to stop near 3
/// years, and asking for more does no harm.
const FULL_SYNC_DAYS_MAX: u32 = 3650;

/// How much of the phone's history a newly linked device asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryRequest {
    /// Don't ask. The device is shaped like a browser.
    Off,
    /// Ask for this many days, and no more than 3650.
    Days(u32),
    /// Ask for as far back as the phone will send.
    All,
}

/// Device properties for `os`, the name shown on the phone.
///
/// Only [`HistoryRequest::Days`] and [`HistoryRequest::All`] ask for the phone's full history, as
/// WhatsApp's Windows app does. That takes the whole row of that app's settings: a browser asking
/// for full history is a shape no real client has.
#[must_use]
pub fn device_props(os: &str, history: HistoryRequest) -> DevicePropsOverride {
    let props = DevicePropsOverride::new().with_os(os);
    let days = match history {
        HistoryRequest::Off => {
            return props.with_platform_type(wa::device_props::PlatformType::CHROME);
        }
        HistoryRequest::Days(days) => days.min(FULL_SYNC_DAYS_MAX),
        HistoryRequest::All => FULL_SYNC_DAYS_MAX,
    };
    let mut config = default_history_sync_config();
    config.full_sync_days_limit = Some(days);
    config.on_demand_ready = Some(true);
    config.complete_on_demand_ready = Some(true);
    props
        .with_platform_type(wa::device_props::PlatformType::UWP)
        .with_require_full_sync(true)
        .with_history_sync_config(config)
}
