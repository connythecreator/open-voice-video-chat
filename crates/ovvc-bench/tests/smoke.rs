use ovvc_bench::{BenchConfig, RunOptions, run_capacity, write_results};

#[test]
fn a_tiny_run_is_self_consistent_and_writes_both_artefacts() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = BenchConfig::smoke();
    config.guilds = 1;
    config.channels = 2;
    config.members = 2;
    config.events = 16;
    config.read_limit = 8;
    config.read_rounds = 1;
    config.body_bytes = 16;

    let data_root = dir.path().join("data");
    let report = run_capacity(
        &config,
        &RunOptions {
            data_dir: Some(data_root.clone()),
            keep_data: false,
        },
    )
    .unwrap();

    assert_eq!(report.append.events, 16);
    assert_eq!(report.setup.events, config.setup_events());
    assert_eq!(report.setup.guilds, 1);
    assert_eq!(report.setup.channels, 2);
    assert_eq!(
        report.reads.guild_scan.events,
        report.setup.events + config.events
    );
    assert_eq!(report.reads.recent_history.samples, 2 * config.read_rounds);
    assert_eq!(report.storage.after_events.guild_shard_files, 1);
    assert_eq!(report.storage.after_events.segment_files, 1);
    assert!(report.storage.incremental_bytes_per_event > 0.0);
    assert!(report.append.events_per_second > 0.0);
    assert_eq!(report.open.after_events.samples, config.open_samples);
    assert!(report.open.after_events.store_open_ms.p50_ms >= 0.0);

    let results = dir.path().join("results");
    let written = write_results(&report, Some(&results)).unwrap();
    let json = std::fs::read_to_string(written.join("result.json")).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["append"]["events"], 16);
    assert_eq!(value["config"]["guilds"], 1);
    assert!(value["environment"]["commit"].is_string());
    assert!(written.join("summary.md").is_file());

    // The throwaway store is removed, leaving only the supplied data root.
    assert_eq!(std::fs::read_dir(&data_root).unwrap().count(), 0);
}
