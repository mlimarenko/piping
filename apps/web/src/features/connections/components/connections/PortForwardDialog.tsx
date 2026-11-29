import { useId, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { isPipingDesktopShell } from "@/app/desktop/runtime";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import {
  Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle,
} from "@/shared/ui-primitives/dialog";
import FormField, { FormFieldControl } from "@/shared/ui-shared/FormField";
import FormGrid from "@/shared/ui-shared/FormGrid";
import type { LiveSession } from "@/features/connections/ConnectionsWorkspace";
import { closePortForward, listPortForwards, openPortForward, type PortForward } from "../../port-forward-api";

const QUERY_KEY = ["desktop", "port-forwards"];

export default function PortForwardDialog({ session, open, onOpenChange, onReturnFocus }: {
  session: LiveSession;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onReturnFocus?: () => void;
}) {
  const { t } = useTranslation();
  const desktop = isPipingDesktopShell();
  const queryClient = useQueryClient();
  const hostId = useId();
  const portId = useId();
  const localPortId = useId();
  const [host, setHost] = useState("127.0.0.1");
  const [port, setPort] = useState("");
  const [localPort, setLocalPort] = useState("");
  const [copied, setCopied] = useState("");
  const [copyFailed, setCopyFailed] = useState(false);
  const list = useQuery({
    queryKey: QUERY_KEY,
    queryFn: listPortForwards,
    enabled: open && desktop,
    refetchInterval: open && desktop ? 2_000 : false,
    retry: false,
  });
  const start = useMutation({
    mutationFn: () => openPortForward(session.id, host.trim(), Number(port), localPort ? Number(localPort) : 0),
    onSuccess: result => {
      queryClient.setQueryData<PortForward[]>(QUERY_KEY, current => [
        ...(current ?? []).filter(item => item.id !== result.id), result,
      ]);
      void queryClient.invalidateQueries({ queryKey: QUERY_KEY });
    },
  });
  const stop = useMutation({
    mutationFn: closePortForward,
    onSuccess: () => { void queryClient.invalidateQueries({ queryKey: QUERY_KEY }); },
  });
  const forwards = (list.data ?? []).filter(item => item.sessionId === session.id);
  const canStart = desktop && session.protocol === "ssh" && session.status === "connected";
  const copy = async (item: PortForward) => {
    setCopyFailed(false);
    try {
      await navigator.clipboard.writeText(`${item.localHost}:${item.localPort}`);
      setCopied(item.id);
    } catch { setCopyFailed(true); }
  };

  return <Dialog open={open} onOpenChange={onOpenChange}>
    <DialogContent className="max-w-xl" onCloseAutoFocus={event => {
      if (onReturnFocus) { event.preventDefault(); onReturnFocus(); }
    }}>
      <DialogHeader>
        <DialogTitle>{t("connections.portForward.title")}</DialogTitle>
        <DialogDescription>{t("connections.portForward.description", { host: session.hostName })}</DialogDescription>
      </DialogHeader>
      {!desktop ? <p className="text-sm leading-relaxed">{t("connections.portForward.desktopRequired")}</p> : <>
        <p className="text-xs leading-relaxed text-muted-foreground">{t("connections.portForward.lifetime")}</p>
        {!canStart && <p role="status" className="text-sm text-muted-foreground">{t("connections.portForward.sessionEnded")}</p>}
        <form onSubmit={event => { event.preventDefault(); if (canStart && !start.isPending) start.mutate(); }}
          className="flex min-w-0 flex-col gap-4">
          <fieldset disabled={!canStart || start.isPending} className="min-w-0">
            <FormGrid className="grid-cols-1 gap-4 sm:grid-cols-2">
              <FormField htmlFor={hostId} label={t("connections.portForward.host")} help={t("connections.portForward.hostHint")}>
                <FormFieldControl><Input id={hostId} value={host} onChange={event => setHost(event.target.value)}
                  required maxLength={253} pattern={"[A-Za-z0-9:.\\-]+"} autoComplete="off" spellCheck={false} /></FormFieldControl>
              </FormField>
              <FormField htmlFor={portId} label={t("connections.portForward.port")}>
                <FormFieldControl><Input id={portId} value={port} onChange={event => setPort(event.target.value)}
                  type="number" inputMode="numeric" min={1} max={65535} step={1} required placeholder="5432" /></FormFieldControl>
              </FormField>
              <FormField htmlFor={localPortId} label={t("connections.portForward.localPort")}>
                <FormFieldControl><Input id={localPortId} value={localPort} onChange={event => setLocalPort(event.target.value)}
                  type="number" inputMode="numeric" min={1} max={65535} step={1}
                  placeholder={t("connections.portForward.automaticPort")} /></FormFieldControl>
              </FormField>
            </FormGrid>
          </fieldset>
          {start.isError && <p role="alert" className="text-sm text-destructive">{t("connections.portForward.startFailed")}</p>}
          <Button type="submit" disabled={!canStart || start.isPending || list.isError || list.isPending} className="self-start max-md:min-h-11 pointer-coarse:min-h-11">
            {t(start.isPending ? "connections.portForward.starting" : "connections.portForward.start")}
          </Button>
        </form>
        <section aria-label={t("connections.portForward.list")} className="min-w-0 border-t border-border pt-4">
          <h3 className="mb-3 text-sm font-medium">{t("connections.portForward.list")}</h3>
          {list.isPending ? <p role="status" className="text-sm text-muted-foreground">{t("loading")}</p>
            : list.isError ? <div role="alert" className="flex flex-wrap items-center gap-2">
              <p className="text-sm text-destructive">{t("connections.portForward.listFailed")}</p>
              <Button type="button" variant="outline" size="sm" className="max-md:min-h-11 pointer-coarse:min-h-11" onClick={() => { void list.refetch(); }}>{t("retry")}</Button>
            </div> : forwards.length === 0
              ? <p className="text-sm text-muted-foreground">{t("connections.portForward.empty")}</p>
              : <ul className="flex min-w-0 flex-col gap-3">
                {forwards.map(item => <li key={item.id} className="flex min-w-0 flex-wrap items-center gap-2 rounded-md border border-border p-3">
                  <div className="min-w-0 flex-1 basis-40">
                    <p className="break-all text-sm font-medium">{item.localHost}:{item.localPort}</p>
                    <p className="break-all text-xs text-muted-foreground">{item.remoteHost}:{item.remotePort}</p>
                    <p className="mt-1 text-xs" role="status">{t(`connections.portForward.states.${item.status}`)}</p>
                    {item.error && item.status === "active" && <p role="alert" className="mt-1 text-xs text-destructive">{t("connections.portForward.streamFailed")}</p>}
                  </div>
                  <Button type="button" variant="outline" size="sm" className="max-md:min-h-11 pointer-coarse:min-h-11" disabled={item.status !== "active"}
                    aria-label={t("connections.portForward.copyAddress", { port: item.localPort })}
                    onClick={() => { void copy(item); }}>{t(copied === item.id ? "connections.portForward.copied" : "connections.portForward.copy")}</Button>
                  {item.status === "active" && <Button type="button" variant="outline" size="sm" className="max-md:min-h-11 pointer-coarse:min-h-11" disabled={stop.isPending}
                    aria-label={t("connections.portForward.stopPort", { port: item.localPort })}
                    onClick={() => stop.mutate(item.id)}>{t("connections.portForward.stop")}</Button>}
                </li>)}
              </ul>}
          {stop.isError && <p role="alert" className="mt-2 text-sm text-destructive">{t("connections.portForward.stopFailed")}</p>}
          {copyFailed && <p role="alert" className="mt-2 text-sm text-destructive">{t("connections.portForward.copyFailed")}</p>}
        </section>
      </>}
    </DialogContent>
  </Dialog>;
}
