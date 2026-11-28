//! Control server: agent hub, browser UI, and HTTP API.

pub mod config;
pub mod hub;
#[cfg(feature = "test-support")]
pub mod integration_tests;
#[cfg(feature = "test-support")]
pub mod media_tests;
pub mod mqtt;
pub mod onvif;
#[cfg(feature = "test-support")]
pub mod onvif_tests;
pub mod routes;
pub mod tls;

pub use config::{ClientAuth, MqttConfig, OnvifConfig, TlsConfig, TlsVersion};
pub use hub::Hub;
pub use routes::build_router;
pub use screen_spy_media::{MediaConfig, MediaInfo, MediaPlane};
pub use tls::{build_media_server_config, build_mqtt_client_config, build_server_config};

#[cfg(feature = "test-support")]
pub fn test_cases() -> Vec<(&'static str, fn())> {
    let mut cases = config::tests::cases();
    cases.extend(hub::tests::cases());
    cases.extend(mqtt::tests::cases());
    cases.extend(tls::tests::cases());
    cases.extend(tls::test_support::cases());
    cases.extend(integration_tests::cases());
    cases.extend(media_tests::cases());
    cases.extend(onvif::tests::cases());
    cases.extend(onvif_tests::cases());
    cases
}
