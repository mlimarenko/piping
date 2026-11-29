import { describe, expect, it } from "vitest";
import { parse } from "yaml";
import {
  buildCollectorArtifact,
  buildDirectConfig,
  buildHttpSdConfig,
  type CollectorTarget,
} from "./collectorConfig";

const collectorUrl = "https://piping.example.test/api/v1/monitoring/sd";

function target(overrides: Partial<CollectorTarget> & { target: string }): CollectorTarget {
  return {
    assignmentId: "a1",
    exporterSlug: "node",
    job: "node",
    labels: { __scheme__: "http", __metrics_path__: "/metrics", piping_job: "node" },
    ...overrides,
  };
}

describe("collector config", () => {
  it("serves the discovery feed from one job and restores the job label", () => {
    const artifact = buildHttpSdConfig(collectorUrl, "device db-01");
    const config = parse(artifact.yaml) as {
      scrape_configs: {
        job_name: string;
        http_sd_configs: { url: string }[];
        relabel_configs: { source_labels: string[]; target_label: string }[];
      }[];
    };

    expect(artifact.fileName).toBe("piping-scrape-configs.yaml");
    expect(config.scrape_configs).toHaveLength(1);
    const [job] = config.scrape_configs;
    expect(job?.job_name).toBe("piping");
    expect(job?.http_sd_configs[0]?.url).toBe(collectorUrl);
    expect(job?.relabel_configs).toContainEqual({
      source_labels: ["piping_job"],
      target_label: "job",
    });
    expect(artifact.yaml).toContain("# Scope: device db-01");
  });

  it("carries a non-default scheme onto the generated job", () => {
    const artifact = buildDirectConfig([
      target({
        target: "10.0.0.6:9100",
        labels: { __scheme__: "https", __metrics_path__: "/custom-metrics", piping_job: "node" },
      }),
    ]);
    const config = parse(artifact.yaml) as {
      scrape_configs: { scheme?: string; metrics_path?: string; static_configs: { targets: string[] }[] }[];
    };

    const [job] = config.scrape_configs;
    expect(job?.scheme).toBe("https");
    expect(job?.metrics_path).toBe("/custom-metrics");
  });

  it("merges targets that share labels and keeps discovery labels off static targets", () => {
    const artifact = buildDirectConfig([
      target({ target: "10.0.0.5:9100" }),
      target({ target: "10.0.0.6:9100" }),
    ]);
    const config = parse(artifact.yaml) as {
      scrape_configs: { static_configs: { targets: string[]; labels?: Record<string, string> }[] }[];
    };

    expect(config.scrape_configs).toHaveLength(1);
    const statics = config.scrape_configs[0]!.static_configs;
    expect(statics).toHaveLength(1);
    expect(statics[0]!.targets).toEqual(["10.0.0.5:9100", "10.0.0.6:9100"]);
    const labels = statics[0]!.labels ?? {};
    expect(labels).not.toHaveProperty("__scheme__");
    expect(labels).not.toHaveProperty("__metrics_path__");
    expect(labels).not.toHaveProperty("job");
  });

  it("never emits secret values for the discovery endpoint", () => {
    const artifact = buildHttpSdConfig(collectorUrl);
    const config = parse(artifact.yaml) as { scrape_configs: Record<string, unknown>[] };

    expect(JSON.stringify(config)).not.toMatch(/token|password|secret/i);
    expect(artifact.yaml).toContain("credentials_file: /etc/prometheus/piping-sd-token");
  });

  it("keeps one artifact name across modes", () => {
    expect(buildCollectorArtifact("http_sd", collectorUrl, []).fileName).toBe(
      buildCollectorArtifact("direct", collectorUrl, []).fileName,
    );
    expect(parse(buildCollectorArtifact("direct", collectorUrl, []).yaml)).toMatchObject({
      scrape_configs: [],
    });
  });

  it("generates valid mTLS gateway YAML with external TLS file refs and multi-exporter __metrics_path__ relabeling (PIP-259)", () => {
    const artifact = buildCollectorArtifact("mtls_gateway", collectorUrl, [], "OPS-515");
    const parsed = parse(artifact.yaml) as {
      scrape_configs: Array<{
        job_name: string;
        scheme: string;
        tls_config: Record<string, string>;
        relabel_configs: Array<Record<string, unknown>>;
      }>;
    };
    expect(parsed.scrape_configs).toHaveLength(1);
    const job = parsed.scrape_configs[0];
    expect(job).toBeDefined();
    if (!job) return;
    expect(job.job_name).toBe("piping-mtls-gateway");
    expect(job.scheme).toBe("https");
    expect(job.tls_config).toEqual({
      ca_file: "/etc/prometheus/tls/ca.crt",
      cert_file: "/etc/prometheus/tls/client.crt",
      key_file: "/etc/prometheus/tls/client.key",
    });
    expect(job.relabel_configs).toEqual(
      expect.arrayContaining([
        expect.objectContaining({
          source_labels: ["piping_job"],
          target_label: "__metrics_path__",
          replacement: "/$1/metrics",
        }),
      ]),
    );
    expect(artifact.yaml).not.toMatch(/BEGIN PRIVATE KEY|password|secret_value/i);
  });

  it("generates valid blackbox probe YAML with __param_target and __param_module relabeling (PIP-259)", () => {
    const artifact = buildCollectorArtifact("blackbox", collectorUrl, []);
    const parsed = parse(artifact.yaml) as {
      scrape_configs: Array<{
        job_name: string;
        metrics_path: string;
        relabel_configs: Array<Record<string, unknown>>;
      }>;
    };
    const bb = parsed.scrape_configs[0];
    expect(bb).toBeDefined();
    if (!bb) return;
    expect(bb.job_name).toBe("piping-blackbox");
    expect(bb.metrics_path).toBe("/probe");
    expect(bb.relabel_configs).toEqual(
      expect.arrayContaining([
        expect.objectContaining({ source_labels: ["__address__"], target_label: "__param_target" }),
        expect.objectContaining({
          source_labels: ["piping_blackbox_module"],
          target_label: "__param_module",
        }),
      ]),
    );
  });
});
