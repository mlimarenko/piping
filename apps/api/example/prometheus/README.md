# Prometheus / VictoriaMetrics examples

This folder contains ready-to-use examples for the monitoring endpoints:

- `GET /metrics`
- `GET /api/v1/monitoring/sd`

Default backend URL in examples: `http://backend:7000`.
Change it to your actual backend address if needed.

## Files

- `prometheus.metrics-only.yml`:
  scrape only backend app metrics.
- `prometheus.sd-default.yml`:
  simple HTTP SD for all hosts, one target-group per host.
- `prometheus.sd-grouped.yml`:
  grouped and filtered SD with richer relabeling.
- `prometheus.multi-jobs.yml`:
  multiple SD jobs for devices and virtual machines using exporter assignments
  from the dedicated monitoring domain.
- `prometheus.sd-secure-token.yml`:
  token-protected metrics and SD endpoints.
- `vmagent.sd.yml`:
  vmagent-compatible config using the same SD endpoint.

## Run examples

Prometheus:

```bash
prometheus --config.file=example/prometheus/prometheus.sd-default.yml
```

VictoriaMetrics vmagent:

```bash
vmagent -promscrape.config=example/prometheus/vmagent.sd.yml -promscrape.httpSDCheckInterval=30s
```

## Notes

- SD endpoint returns Prometheus/VictoriaMetrics `http_sd_config` JSON:
  `[{ "targets": [...], "labels": {...} }]`.
- Scrape targets come from the dedicated monitoring model:
  `monitoring_profile`, its `monitoring_profile_item` rows, and
  `monitoring_profile_assignment`. Assign profiles globally or to a site,
  tenant, role, host, device, or virtual machine. Every enabled assignment
  expands to its profile's enabled items; item overrides win over exporter
  defaults.
- The SD query only filters and formats the already configured monitoring
  model. Common params are `kind`, `target`, `group_by`, `site_id`,
  `tenant_id`, `role_id`, `status`, `search`, `label`, and
  `dedup`.
- Machine SD rejects `limit` and `offset`; they remain available on the human
  preview. One request reads label settings, inventory and monitoring
  assignments in a single read-only PostgreSQL repeatable-read snapshot. Changes
  committed after the snapshot starts appear only on a later request. Inventory
  is scanned in ordered batches of 256; at most `min(10 * sd_max_limit, 100000)`
  matching hosts are scanned, including hosts filtered out after enrichment. At
  most `min(sd_max_limit, 100000)` targets are materialized before deduplication.
  Exceeding either budget, a database failure, or a rejected query returns a
  non-200 response rather than a partial feed. Use inventory filters to reduce
  the feed when a budget is exceeded; offset pages are not independent shards.
- Preview pages are for inspection under the signed-in user's monitoring and
  target visibility permissions, not collector input. Use the machine `/sd`
  endpoint with SD authentication in collector configuration.
- Preview `total` counts eligible visible hosts before host pagination;
  `matched_hosts` also includes visible candidates excluded from scraping.
  `limit` and `offset` describe the host page, not a machine-feed partition.
  `complete` is true only when that page contains the entire eligible set.
  `reason_totals` uses the coverage explanations for disabled assignments,
  missing targets and status exclusions. A scan or target budget overflow
  refuses the preview rather than publishing an incomplete total.
- vmagent configures HTTP SD refresh with `-promscrape.httpSDCheckInterval`;
  Prometheus uses `refresh_interval` inside `http_sd_configs`. The examples
  retain strict native validation rather than ignoring unsupported fields.
- UI metric previews come from `monitoring_metric_query`,
  `monitoring_query_source`, and `monitoring_metric_set_assignment`.
  Query sources default to polling every 60 seconds and retaining 5 samples.
- Add `authorization` under `http_sd_configs`; SD is token-protected unless
  `[monitoring].sd_public_enabled` / `PIPING_MONITORING__SD_PUBLIC_ENABLED` is
  explicitly set to `true`.
- Add scrape `authorization` when `PIPING_MONITORING__METRICS_TOKEN` is set.
