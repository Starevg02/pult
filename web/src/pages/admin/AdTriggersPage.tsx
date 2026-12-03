// «События AD»: триггеры по фактам синхронизации (истекла, не входили, отключён вручную), сверка доступа и найденные
// события. Смотреть — `directory.report` или `directory.manage`, менять — `directory.manage`.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type TriggerEvent, type TriggerEvents, type TriggerMode, type TriggerRule, type TriggerSettings, type TriggerStatus } from "../../api/client";
import { formatDate, formatDay } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, Card, Empty, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { dyn, type Tone } from "../helpdesk/helpdeskUtil";
import { TicketLink } from "../helpdesk/parts";

const KINDS = ["expired", "inactive", "disabled"] as const;
// `missing` своего триггера не имеет: это отчёт триггера «отключена».
const EVENT_KINDS = [...KINDS, "missing"] as const;
const PAGE = 50;
const MODES: TriggerMode[] = ["off", "report", "ticket"];
const STATUSES = ["held", "report", "ticket", "dismissed", "baseline"] as const;
const statusTone: Record<string, Tone> = { new: "accent", report: "accent", held: "bad", ticket: "ok" };

export function AdTriggersPage() {
  const { t } = useTranslation();
  const manage = can(useMe().data, "directory.manage");
  const q = useQuery({ queryKey: ["ad-triggers"], queryFn: () => ok<TriggerStatus>(api.GET("/api/admin/directory/triggers")) });
  return (
    <div className="mx-auto max-w-5xl space-y-4">
      <PageHeader title={t("admin.menu.adTriggers")} subtitle={t("adTriggers.intro")} />
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data?.blocked && (
        <Card className="p-3 text-sm">
          <Badge tone="bad">{t("adTriggers.paused")}</Badge> {dyn(t, `adTriggers.blocked.${q.data.blocked}`)}
        </Card>
      )}
      {(q.data?.held ?? 0) > 0 && (
        <Card className="p-3 text-sm">
          <Badge tone="bad">{t("adTriggers.heldBadge", { n: q.data?.held })}</Badge> {t("adTriggers.heldHint")}
        </Card>
      )}
      {q.data && manage && <SettingsForm s={q.data} />}
      <Events manage={manage} />
    </div>
  );
}

function SettingsForm({ s }: { s: TriggerStatus }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [v, setV] = useState<TriggerSettings>(s.settings);
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: (b: TriggerSettings) => ok<TriggerStatus>(api.PUT("/api/admin/directory/triggers", { body: b })),
    onSuccess: (r) => {
      qc.setQueryData(["ad-triggers"], r);
      setV(r.settings);
      void qc.invalidateQueries({ queryKey: ["ad-trigger-events"] });
    },
  });
  const rule = (k: (typeof KINDS)[number], patch: Partial<TriggerRule>) => setV({ ...v, [k]: { ...v[k], ...patch } });
  const num = (key: "inactive_days" | "max_per_day" | "reconcile_days", min: number, max: number) => (
    <Input type="number" min={min} max={max} value={v[key]} onChange={(e) => setV({ ...v, [key]: Number(e.target.value) || 0 })} />
  );
  return (
    <Card className="space-y-4 p-4">
      {KINDS.map((k) => {
        const r = v[k];
        const problem = r.mode === "ticket" ? s.scenarios.find((x) => x.id === r.scenario_id)?.problem : null;
        return (
          <div key={k} className="grid gap-3 border-b border-line pb-4 sm:grid-cols-2">
            <Field label={dyn(t, `adTriggers.kind.${k}`)} hint={dyn(t, `adTriggers.kindHint.${k}`)}>
              <Select value={r.mode} onChange={(e) => rule(k, { mode: e.target.value as TriggerMode })}>
                {MODES.map((m) => (
                  <option key={m} value={m}>
                    {dyn(t, `adTriggers.mode.${m}`)}
                  </option>
                ))}
              </Select>
            </Field>
            {r.mode !== "off" && (
              <Field label={t("adTriggers.scenario")} hint={problem ?? t("adTriggers.scenarioHint")}>
                <Select value={r.scenario_id ?? ""} onChange={(e) => rule(k, { scenario_id: e.target.value || null })}>
                  <option value="">{t("helpdesk.choose")}</option>
                  {s.scenarios.map((x) => (
                    <option key={x.id} value={x.id} disabled={!!x.problem && x.id !== r.scenario_id} title={x.problem ?? undefined}>
                      {x.problem ? `${x.name} — ${x.problem}` : x.name}
                    </option>
                  ))}
                </Select>
              </Field>
            )}
            {k === "inactive" && r.mode !== "off" && (
              <Field label={t("adTriggers.inactiveDays")} hint={t("adTriggers.inactiveDaysHint")}>
                {num("inactive_days", 14, 3650)}
              </Field>
            )}
          </div>
        );
      })}
      <Field label={t("adTriggers.maxPerDay")} hint={t("adTriggers.maxPerDayHint")}>
        {num("max_per_day", 1, 1000)}
      </Field>
      <div className="space-y-2">
        <label className="flex items-center gap-2 text-sm">
          <input type="checkbox" checked={v.reconcile} onChange={(e) => setV({ ...v, reconcile: e.target.checked })} />
          {t("adTriggers.reconcile")}
        </label>
        <p className="text-xs text-muted">{t("adTriggers.reconcileHint")}</p>
        {v.reconcile && <Field label={t("adTriggers.reconcileDays")}>{num("reconcile_days", 1, 90)}</Field>}
      </div>
      {save.error && <ErrorBox error={save.error} />}
      <div className="flex justify-end">
        <Button variant="primary" disabled={save.isPending} onClick={() => save.mutate(v)}>
          {t("common.save")}
        </Button>
      </div>
    </Card>
  );
}

function Events({ manage }: { manage: boolean }) {
  const { t } = useTranslation();
  const [kind, setKind] = useState("");
  const [status, setStatus] = useState("");
  const [offset, setOffset] = useState(0);
  const qc = useQueryClient();
  const filter = { ...(kind ? { kind } : {}), ...(status ? { status } : {}) };
  const q = useQuery({
    queryKey: ["ad-trigger-events", kind, status, offset],
    queryFn: () => ok<TriggerEvents>(api.GET("/api/admin/directory/triggers/events", { params: { query: { ...filter, offset, limit: PAGE } } })),
  });
  const { items = [], total = 0, open = 0, as_of } = q.data ?? {};
  const dismissAll = useMutation({
    mutationFn: (asOf: string) => ok(api.POST("/api/admin/directory/triggers/events/dismiss", { body: { ...filter, as_of: asOf } })),
    onSuccess: () => setOffset(0),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: ["ad-triggers"] });
      void qc.invalidateQueries({ queryKey: ["ad-trigger-events"] });
    },
  });
  const pick = (set: (v: string) => void) => (e: { target: { value: string } }) => {
    set(e.target.value);
    setOffset(0);
  };
  return (
    <section className="space-y-2">
      <h2 className="text-sm font-semibold text-muted">{t("adTriggers.events")}</h2>
      <div className="flex flex-wrap gap-2">
        <Select className="w-auto" aria-label={t("adTriggers.event")} value={kind} onChange={pick(setKind)}>
          <option value="">{t("adTriggers.anyKind")}</option>
          {EVENT_KINDS.map((k) => (
            <option key={k} value={k}>
              {dyn(t, `adTriggers.kind.${k}`)}
            </option>
          ))}
        </Select>
        <Select className="w-auto" aria-label={t("adTriggers.statusLabel")} value={status} onChange={pick(setStatus)}>
          <option value="">{t("adTriggers.anyStatus")}</option>
          {STATUSES.map((s) => (
            <option key={s} value={s}>
              {dyn(t, `adTriggers.status.${s}`)}
            </option>
          ))}
        </Select>
        {manage && open > 0 && as_of && (
          <Button className="ml-auto" disabled={dismissAll.isPending} onClick={() => window.confirm(t("adTriggers.dismissAllConfirm", { n: open })) && dismissAll.mutate(as_of)}>
            {t("adTriggers.dismissAll", { n: open })}
          </Button>
        )}
      </div>
      {dismissAll.error && <ErrorBox error={dismissAll.error} />}
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && items.length === 0 && <Empty>{t("adTriggers.empty")}</Empty>}
      {items.length > 0 && (
        <Card className="overflow-x-auto">
          <table className="w-full text-sm">
            <thead className="border-b border-line text-left text-xs text-muted">
              <tr>
                <th className="px-3 py-2 font-medium">{t("adTriggers.detected")}</th>
                <th className="px-3 py-2 font-medium">{t("adTriggers.account")}</th>
                <th className="px-3 py-2 font-medium">{t("adTriggers.event")}</th>
                <th className="px-3 py-2 font-medium">{t("adTriggers.statusLabel")}</th>
                <th className="px-3 py-2 font-medium" />
              </tr>
            </thead>
            <tbody>
              {items.map((e) => (
                <EventRow key={e.id} e={e} manage={manage} />
              ))}
            </tbody>
          </table>
        </Card>
      )}
      {total > PAGE && (
        <div className="flex items-center justify-end gap-2 text-sm">
          <span className="text-muted">{t("adReport.page", { from: offset + 1, to: Math.min(offset + PAGE, total), total })}</span>
          <Button disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
            ←
          </Button>
          <Button disabled={offset + PAGE >= total} onClick={() => setOffset(offset + PAGE)}>
            →
          </Button>
        </div>
      )}
    </section>
  );
}

function EventRow({ e, manage }: { e: TriggerEvent; manage: boolean }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const refresh = () => {
    void qc.invalidateQueries({ queryKey: ["ad-triggers"] });
    void qc.invalidateQueries({ queryKey: ["ad-trigger-events"] });
  };
  const ticket = useMutation({
    mutationFn: () => ok(api.POST("/api/admin/directory/triggers/events/{id}/ticket", { params: { path: { id: e.id } } })),
    onSettled: refresh,
  });
  const dismiss = useMutation({
    mutationFn: () => ok(api.POST("/api/admin/directory/triggers/events/{id}/dismiss", { params: { path: { id: e.id } } })),
    onSettled: refresh,
  });
  const open = e.status === "report" || e.status === "held";
  const busy = ticket.isPending || dismiss.isPending;
  return (
    <tr className="border-b border-line align-top last:border-0">
      <td className="px-3 py-2 text-xs whitespace-nowrap text-muted">{formatDate(e.detected_at, i18n.language)}</td>
      <td className="px-3 py-2">
        <div className="font-medium">{e.person_name ?? t("adTriggers.noPerson")}</div>
        <div className="font-mono text-xs text-muted">{e.login}</div>
      </td>
      <td className="px-3 py-2">
        {dyn(t, `adTriggers.kind.${e.kind}`)}
        <div className="text-xs text-muted">
          {e.since
            ? t(`adTriggers.since.${e.kind as (typeof KINDS)[number]}`, { date: formatDay(e.since, i18n.language) })
            : dyn(t, `adTriggers.sinceUnknown.${e.kind}`)}
        </div>
      </td>
      <td className="px-3 py-2">
        <Badge tone={statusTone[e.status] ?? "muted"}>{dyn(t, `adTriggers.status.${e.status}`)}</Badge>{" "}
        {e.ticket_number != null && (
          <TicketLink number={e.ticket_number} className="font-mono text-xs text-accent">
            #{e.ticket_number}
          </TicketLink>
        )}
        {e.decided_by_name && <div className="text-xs text-muted">{e.decided_by_name}</div>}
        {e.gone_at && <div className="text-xs text-muted">{t("adTriggers.gone", { date: formatDate(e.gone_at, i18n.language) })}</div>}
        {e.error && <div className="text-xs text-bad">{e.error}</div>}
        {(ticket.error || dismiss.error) && <ErrorBox error={ticket.error ?? dismiss.error} />}
      </td>
      <td className="space-x-1 px-3 py-2 text-right whitespace-nowrap">
        {manage && open && !e.gone_at && e.person_id && e.kind !== "missing" && (
          <Button className="px-2 py-0.5 text-xs" disabled={busy} onClick={() => ticket.mutate()}>
            {t("adTriggers.createTicket")}
          </Button>
        )}
        {manage && open && (
          <Button className="px-2 py-0.5 text-xs" variant="ghost" disabled={busy} onClick={() => dismiss.mutate()}>
            {t("adTriggers.dismiss")}
          </Button>
        )}
      </td>
    </tr>
  );
}
