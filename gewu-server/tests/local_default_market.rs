#![cfg(target_os = "linux")]
//! Development markets must be explicitly enabled, even with no config file.
use gewu_server::config::Config;
use gewu_server::experts::{ExpertCatalog, ExpertConfig};

#[test]
fn an_omitted_or_disabled_market_does_not_contact_a_development_server() {
    let zero_config: Config = serde_json::from_value(serde_json::json!({})).unwrap();
    assert_eq!(zero_config.experts.default_market, None);
    let root = tempfile::tempdir().unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), zero_config.experts).unwrap();
    assert!(catalog.markets().is_empty());

    let explicit: Config = serde_json::from_value(serde_json::json!({"experts": {}})).unwrap();
    assert_eq!(explicit.experts.default_market, Some(false));

    let opted_out: Config =
        serde_json::from_value(serde_json::json!({"experts": {"default_market": false}})).unwrap();
    assert_eq!(opted_out.experts.default_market, Some(false));

    assert_eq!(ExpertConfig::default().default_market, Some(false));
    assert!(ExpertConfig::default().markets.is_empty());
}

#[test]
fn explicit_opt_in_uses_the_signed_public_market_unless_overridden() {
    let root = tempfile::tempdir().unwrap();
    let catalog = ExpertCatalog::new(
        root.path().join("cache"),
        ExpertConfig {
            default_market: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    let markets = catalog.markets();
    assert_eq!(markets.len(), 1);
    assert_eq!(markets[0].id, "gewu-expert-beta");
    assert_eq!(markets[0].key_id, "explorer-beta-v1");
    assert!(
        markets[0]
            .index_url
            .starts_with("https://experts.regulogen.cn/")
    );

    // An explicit market replaces the default; an inert config keeps none.
    let explicit = ExpertCatalog::new(
        root.path().join("cache2"),
        ExpertConfig {
            markets: vec![markets[0].clone()],
            default_market: Some(true),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(explicit.markets().len(), 1);
    let inert = ExpertCatalog::new(root.path().join("cache3"), ExpertConfig::default()).unwrap();
    assert!(inert.markets().is_empty());
}
