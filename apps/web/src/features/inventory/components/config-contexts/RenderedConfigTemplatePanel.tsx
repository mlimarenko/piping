import { useQuery } from "@tanstack/react-query";
import { Download, FileCode2, RefreshCw } from "lucide-react";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import {
  getHostRenderedConfig,
  type HostRenderedConfigResponse,
} from "../../config-templates-api";

interface RenderedConfigTemplatePanelProps {
  kind: "device" | "virtual-machine";
  entityId: string;
}

function sourceLabel(source: string | null | undefined): string {
  switch (source) {
    case "direct":
      return "Direct assignment";
    case "role":
      return "Inherited from role";
    case "platform":
      return "Inherited from platform";
    default:
      return "Unknown source";
  }
}

function downloadRenderedConfig(data: HostRenderedConfigResponse) {
  if (data.rendered == null) return;
  const blob = new Blob([data.rendered], {
    type: data.mime_type ?? "text/plain; charset=utf-8",
  });
  const url = URL.createObjectURL(blob);
  const link = document.createElement("a");
  link.href = url;
  link.download = data.filename ?? `${data.host_name}.txt`;
  document.body.appendChild(link);
  link.click();
  document.body.removeChild(link);
  URL.revokeObjectURL(url);
}

export default function RenderedConfigTemplatePanel({
  kind,
  entityId,
}: Readonly<RenderedConfigTemplatePanelProps>) {
  const query = useQuery({
    queryKey: ["rendered-config-template", kind, entityId],
    queryFn: () => getHostRenderedConfig(kind, entityId),
  });

  const data = query.data;

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label="Rendered configuration"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <FileCode2
            className="size-4 text-muted-foreground"
            aria-hidden="true"
          />
          <h2 className="text-base font-semibold">Rendered configuration</h2>
          {data?.status === "rendered" && data.template_name && (
            <>
              <Badge variant="secondary">{data.template_name}</Badge>
              <Badge variant="outline">{sourceLabel(data.source)}</Badge>
              {data.template_revision != null && (
                <Badge variant="outline">rev {data.template_revision}</Badge>
              )}
            </>
          )}
          {data?.status === "unassigned" && (
            <Badge variant="outline">No template assigned</Badge>
          )}
        </div>
        <div className="flex items-center gap-2">
          <Button
            type="button"
            size="sm"
            variant="ghost"
            onClick={() => {
              void query.refetch();
            }}
            disabled={query.isFetching}
          >
            <RefreshCw className="size-3.5" />
            Refresh
          </Button>
          {data?.status === "rendered" && data.rendered != null && (
            <Button
              type="button"
              size="sm"
              variant="outline"
              onClick={() => downloadRenderedConfig(data)}
            >
              <Download className="size-3.5" />
              Download
            </Button>
          )}
        </div>
      </div>

      {query.isPending && (
        <p className="text-xs text-muted-foreground">
          Rendering configuration preview...
        </p>
      )}

      {query.isError && (
        <div
          role="alert"
          className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          {query.error instanceof Error
            ? query.error.message
            : "Failed to render configuration template."}
        </div>
      )}

      {data?.status === "unassigned" && (
        <p className="text-xs text-muted-foreground">
          No config template assigned directly, via device role, or via platform.
        </p>
      )}

      {data?.status === "rendered" && data.rendered != null && (
        <div className="flex flex-col gap-2">
          <pre className="max-h-80 overflow-auto rounded-md border border-border bg-muted/40 p-3 font-mono text-xs leading-relaxed">
            {data.rendered}
          </pre>
          <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs text-muted-foreground">
            {data.filename && <span>File: {data.filename}</span>}
            {data.bytes != null && <span>{data.bytes} bytes</span>}
            {data.sha256 && (
              <span className="font-mono">
                SHA-256: {data.sha256.slice(0, 16)}...
              </span>
            )}
          </div>
        </div>
      )}
    </section>
  );
}
