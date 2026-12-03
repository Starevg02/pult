// «Кадровые события»: приём, увольнение и перевод из кадровой системы или CSV — журнал, разбор, ключи, настройки.
// Журнал и разбор — `helpdesk.hr.events`, ключи, настройки и массовые события — `helpdesk.hr.manage`.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ApiError, ok, type HrCsv, type HrEvent, type HrEvents, type HrKeyCreated, type HrSettings, type HrStatus, type Person } from "../../api/client";
import { formatDate, formatDay, toBase64 } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, Card, CopyButton, Dialog, Empty, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { PersonPicker } from "../helpdesk/NewTicketPage";
import { dyn, type Tone } from "../helpdesk/helpdeskUtil";
import { TicketLink } from "../helpdesk/parts";

const KINDS = ["hire", "dismissal", "transfer"] as const;
const STATUSES = ["review", "held", "new", "ticket", "cancelled", "dismissed"] as const;
const PAGE = 50;
const statusTone: Record<string, Tone> = { new: "accent", review: "bad", held: "bad", ticket: "ok" };
const resultTone: Record<string, Tone> = { accepted: "ok", updated: "accent", cancelled: "accent", too_late: "accent", unchanged: "muted", not_found: "muted" };
/** Дата без времени — местный день, а не полночь UTC. */
const day = (d: string, lang: string) => formatDay(`${d}T00:00`, lang);

function useRefresh() {
  const qc = useQueryClient();
  return () => {
    void qc.invalidateQueries({ queryKey: ["hr"] });
    void qc.invalidateQueries({ queryKey: ["hr-events"] });
  };
}

export function HrEventsPage() {
  const { t } = useTranslation();
  const me = useMe().data;
  const [csv, setCsv] = useState(false);
  const manage = can(me, "helpdesk.hr.manage");
  const work = can(me, "helpdesk.hr.events");
  const q = useQuery({ queryKey: ["hr"], queryFn: () => ok<HrStatus>(api.GET("/api/admin/helpdesk/hr")) });
  return (
    <div className="mx-auto max-w-5xl space-y-4">
      <PageHeader title={t("admin.menu.hrEvents")} subtitle={t("hr.intro")}>
        {work && (
          <Button disabled={!q.data?.settings.enabled} onClick={() => setCsv(true)}>
            {t("hr.csv")}
          </Button>
        )}
      </PageHeader>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && !q.data.settings.enabled && <Card className="p-3 text-sm">{t("hr.off")}</Card>}
      {q.data && <Scenarios s={q.data} />}
      {q.data && manage && <SettingsForm s={q.data} />}
      {q.data && manage && <Keys s={q.data} />}
      <Journal held={manage ? q.data?.held : undefined} work={work} />
      {csv && <CsvDialog onClose={() => setCsv(false)} />}
    </div>
  );
}

function Scenarios({ s }: { s: HrStatus }) {
  const { t } = useTranslation();
  const bad = s.scenarios.filter((x) => x.problem);
  if (bad.length === 0) return null;
  return (
    <Card className="space-y-1 p-3 text-sm">
      <div className="font-medium">{t("hr.notReady")}</div>
      {bad.map((x) => (
        <div key={x.code}>
          {x.name}: <span className="text-muted">{x.problem}</span>
        </div>
      ))}
    </Card>
  );
}

function SettingsForm({ s }: { s: HrStatus }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [v, setV] = useState<HrSettings>(s.settings);
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: () => ok<HrStatus>(api.PUT("/api/admin/helpdesk/hr", { body: v })),
    onSuccess: (r) => {
      qc.setQueryData(["hr"], r);
      setV(r.settings);
    },
  });
  const num = (key: "max_per_day" | "retention_days", min: number, max: number) => (
    <Input type="number" min={min} max={max} value={v[key]} onChange={(e) => setV({ ...v, [key]: Number(e.target.value) || 0 })} />
  );
  return (
    <Card className="space-y-3 p-4">
      <label className="flex items-center gap-2 text-sm">
        <input type="checkbox" checked={v.enabled} onChange={(e) => setV({ ...v, enabled: e.target.checked })} />
        {t("hr.enabled")}
      </label>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={t("hr.maxPerDay")} hint={t("hr.maxPerDayHint")}>
          {num("max_per_day", 1, 1000)}
        </Field>
        <Field label={t("hr.retention")} hint={t("hr.retentionHint")}>
          {num("retention_days", 30, 3650)}
        </Field>
      </div>
      {save.error && <ErrorBox error={save.error} />}
      <div className="flex justify-end">
        <Button variant="primary" disabled={save.isPending} onClick={() => save.mutate()}>
          {t("common.save")}
        </Button>
      </div>
    </Card>
  );
}

function Keys({ s }: { s: HrStatus }) {
  const { t, i18n } = useTranslation();
  const refresh = useRefresh();
  const [name, setName] = useState("");
  const [days, setDays] = useState(365);
  const create = useMutation({
    mutationFn: () => ok<HrKeyCreated>(api.POST("/api/admin/helpdesk/hr/keys", { body: { name, days } })),
    onSuccess: () => {
      setName("");
      refresh();
    },
  });
  const revoke = useMutation({
    mutationFn: (id: string) => ok(api.DELETE("/api/admin/helpdesk/hr/keys/{id}", { params: { path: { id } } })),
    onSettled: refresh,
  });
  return (
    <Card className="space-y-3 p-4">
      <div>
        <h2 className="text-sm font-semibold">{t("hr.keys")}</h2>
        <p className="text-xs text-muted">{t("hr.keysHint")}</p>
      </div>
      {s.keys.map((k) => (
        <div key={k.id} className="flex flex-wrap items-center gap-2 border-b border-line pb-2 text-sm">
          <span className="font-medium">{k.name}</span>
          {k.dead ? <Badge tone="muted">{t("hr.keyDead")}</Badge> : <span className="text-xs text-muted">{t("hr.keyUntil", { date: formatDay(k.expires_at, i18n.language) })}</span>}
          <span className="text-xs text-muted">
            {k.created_by_name} · {k.last_used_at ? t("hr.keyUsed", { date: formatDate(k.last_used_at, i18n.language) }) : t("hr.keyUnused")}
          </span>
          {k.owner_disabled && !k.dead && <Badge tone="bad">{t("hr.keyOwnerOff")}</Badge>}
          {!k.dead && (
            <Button className="ml-auto px-2 py-0.5 text-xs" variant="ghost" disabled={revoke.isPending} onClick={() => window.confirm(t("hr.revokeConfirm", { name: k.name })) && revoke.mutate(k.id)}>
              {t("hr.revoke")}
            </Button>
          )}
        </div>
      ))}
      <div className="flex flex-wrap items-end gap-2">
        <Field label={t("hr.keyName")}>
          <Input value={name} maxLength={100} onChange={(e) => setName(e.target.value)} />
        </Field>
        <Field label={t("hr.keyDays")}>
          <Input type="number" min={1} max={730} value={days} onChange={(e) => setDays(Number(e.target.value) || 0)} />
        </Field>
        <Button disabled={create.isPending || !name.trim()} onClick={() => create.mutate()}>
          {t("hr.keyCreate")}
        </Button>
      </div>
      {(create.error ?? revoke.error) && <ErrorBox error={create.error ?? revoke.error} />}
      {create.data && (
        <Dialog open onClose={() => create.reset()} title={t("hr.keyReady")}>
          <p className="text-sm text-muted">{t("hr.keyOnce")}</p>
          <div className="mt-3 flex gap-2">
            <Input readOnly value={create.data.key} aria-label={t("hr.keyReady")} className="font-mono" />
            <CopyButton value={create.data.key} label={t("hr.keyReady")} />
          </div>
        </Dialog>
      )}
    </Card>
  );
}

/** `held` — сколько событий каждого вида ждёт подтверждения; без права подтверждать — пусто. */
function Journal({ held, work }: { held: HrStatus["held"] | undefined; work: boolean }) {
  const { t } = useTranslation();
  const refresh = useRefresh();
  const [kind, setKind] = useState("");
  const [status, setStatus] = useState("");
  const [offset, setOffset] = useState(0);
  const q = useQuery({
    queryKey: ["hr-events", kind, status, offset],
    queryFn: () =>
      ok<HrEvents>(api.GET("/api/admin/helpdesk/hr/events", { params: { query: { ...(kind ? { kind } : {}), ...(status ? { status } : {}), offset, limit: PAGE } } })),
  });
  const { items = [], total = 0 } = q.data ?? {};
  // Число на сервере успело измениться — отказ, и страница покажет новое.
  const release = useMutation({
    mutationFn: (body: { kind: string; count: number }) => ok(api.POST("/api/admin/helpdesk/hr/events/release", { body })),
    onSettled: refresh,
  });
  const pick = (set: (v: string) => void) => (e: { target: { value: string } }) => {
    set(e.target.value);
    setOffset(0);
  };
  return (
    <section className="space-y-2">
      <h2 className="text-sm font-semibold text-muted">{t("hr.journal")}</h2>
      <div className="flex flex-wrap gap-2">
        <Select className="w-auto" aria-label={t("hr.event")} value={kind} onChange={pick(setKind)}>
          <option value="">{t("hr.anyKind")}</option>
          {KINDS.map((k) => (
            <option key={k} value={k}>
              {dyn(t, `hr.kind.${k}`)}
            </option>
          ))}
        </Select>
        <Select className="w-auto" aria-label={t("hr.statusLabel")} value={status} onChange={pick(setStatus)}>
          <option value="">{t("hr.anyStatus")}</option>
          {STATUSES.map((s) => (
            <option key={s} value={s}>
              {dyn(t, `hr.status.${s}`)}
            </option>
          ))}
        </Select>
        {KINDS.map((k) => {
          const n = held?.[k] ?? 0;
          if (n === 0 || (kind && kind !== k)) return null;
          const v = { kind: dyn(t, `hr.kind.${k}`), n };
          return (
            <Button key={k} disabled={release.isPending} onClick={() => window.confirm(t("hr.releaseConfirm", v)) && release.mutate({ kind: k, count: n })}>
              {t("hr.release", v)}
            </Button>
          );
        })}
      </div>
      {release.error && <ErrorBox error={release.error} />}
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && items.length === 0 && <Empty>{t("hr.empty")}</Empty>}
      {items.length > 0 && (
        <Card className="overflow-x-auto">
          <table className="w-full text-sm">
            <thead className="border-b border-line text-left text-xs text-muted">
              <tr>
                <th className="px-3 py-2 font-medium">{t("hr.received")}</th>
                <th className="px-3 py-2 font-medium">{t("hr.event")}</th>
                <th className="px-3 py-2 font-medium">{t("hr.employee")}</th>
                <th className="px-3 py-2 font-medium">{t("hr.statusLabel")}</th>
                <th className="px-3 py-2 font-medium" />
              </tr>
            </thead>
            <tbody>
              {items.map((e) => (
                <EventRow key={e.id} e={e} work={work} />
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

function EventRow({ e, work }: { e: HrEvent; work: boolean }) {
  const { t, i18n } = useTranslation();
  const refresh = useRefresh();
  const [open, setOpen] = useState(false);
  const dismiss = useMutation({
    mutationFn: () => ok(api.POST("/api/admin/helpdesk/hr/events/{id}/dismiss", { params: { path: { id: e.id } } })),
    onSettled: refresh,
  });
  const place = [e.department, e.position, e.room].filter(Boolean).join(", ");
  return (
    <tr className="border-b border-line align-top last:border-0">
      <td className="px-3 py-2 text-xs whitespace-nowrap text-muted">
        {formatDate(e.received_at, i18n.language)}
        <div>{dyn(t, `hr.source.${e.source}`)}</div>
      </td>
      <td className="px-3 py-2">
        {dyn(t, `hr.kind.${e.kind}`)}
        <div className="text-xs text-muted">
          {day(e.date, i18n.language)}
          {e.end_date && ` — ${day(e.end_date, i18n.language)}`}
        </div>
        <div className="font-mono text-xs text-muted">{e.event_id}</div>
      </td>
      <td className="px-3 py-2">
        <div className="font-medium">{e.name}</div>
        <div className="text-xs text-muted">
          {t("hr.number", { n: e.employee_id })}
          {e.person_name && ` → ${e.person_name}`}
        </div>
        {place && <div className="text-xs text-muted">{place}</div>}
      </td>
      <td className="px-3 py-2">
        <Badge tone={statusTone[e.status] ?? "muted"}>{dyn(t, `hr.status.${e.status}`)}</Badge>{" "}
        {e.ticket_number != null && (
          <TicketLink number={e.ticket_number} className="font-mono text-xs text-accent">
            #{e.ticket_number}
          </TicketLink>
        )}
        {e.reason && <div className="text-xs text-bad">{e.reason}</div>}
        {e.late && <div className="text-xs text-bad">{dyn(t, `hr.late.${e.late}`)}</div>}
        {dismiss.error && <ErrorBox error={dismiss.error} />}
        {open && <ResolveDialog e={e} onClose={() => setOpen(false)} />}
      </td>
      <td className="space-x-1 px-3 py-2 text-right whitespace-nowrap">
        {work && e.status === "review" && (
          <Button className="px-2 py-0.5 text-xs" onClick={() => setOpen(true)}>
            {t("hr.resolve")}
          </Button>
        )}
        {work && (e.status === "review" || e.status === "held") && (
          <Button className="px-2 py-0.5 text-xs" variant="ghost" disabled={dismiss.isPending} onClick={() => dismiss.mutate()}>
            {t("hr.dismiss")}
          </Button>
        )}
      </td>
    </tr>
  );
}

function ResolveDialog({ e, onClose }: { e: HrEvent; onClose: () => void }) {
  const { t } = useTranslation();
  const refresh = useRefresh();
  const [person, setPerson] = useState<Person | null>(null);
  const [manager, setManager] = useState<Person | null>(null);
  const [confirm, setConfirm] = useState(false);
  const save = useMutation({
    mutationFn: () =>
      ok(
        api.POST("/api/admin/helpdesk/hr/events/{id}/resolve", {
          params: { path: { id: e.id } },
          body: { person_id: person?.id ?? null, manager_id: manager?.id ?? null, confirm },
        }),
      ),
    onSuccess: () => {
      refresh();
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={`${dyn(t, `hr.kind.${e.kind}`)}: ${e.name}`}>
      <div className="space-y-3">
        {e.reason && <p className="text-sm">{e.reason}</p>}
        {e.kind !== "hire" && (
          <Field label={t("hr.whose", { n: e.employee_id })} hint={e.person_name ? t("hr.linked", { name: e.person_name }) : t("hr.whoseHint")}>
            <PersonPicker value={person} onPick={setPerson} autoFocus={false} />
          </Field>
        )}
        {e.kind !== "dismissal" && (
          <Field label={t("hr.manager")} hint={e.manager_id ? t("hr.number", { n: e.manager_id }) : undefined}>
            <PersonPicker value={manager} onPick={setManager} autoFocus={false} />
          </Field>
        )}
        {e.needs_confirm && (
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={confirm} onChange={(x) => setConfirm(x.target.checked)} />
            {t("hr.confirm")}
          </label>
        )}
        <p className="text-xs text-muted">{t("hr.resolveHint")}</p>
        {save.error && <ErrorBox error={save.error} />}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button variant="primary" disabled={save.isPending} onClick={() => save.mutate()}>
            {t("hr.recheck")}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

/** Загрузка CSV: проверка по строкам, потом подтверждение. Кодировку определяет сервер. */
function CsvDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const refresh = useRefresh();
  const [file, setFile] = useState<File | null>(null);
  const run = useMutation({
    // `confirm` — хеш проверенного файла: изменился — сервер только проверит его снова.
    mutationFn: async ({ f, confirm }: { f: File; confirm?: string }) =>
      ok<HrCsv>(api.POST("/api/admin/helpdesk/hr/csv", { body: { file: await toBase64(f), confirm: confirm ?? null } })),
    onSuccess: (r) => r.applied && refresh(),
  });
  const rows = run.data?.rows ?? [];
  const good = rows.filter((r) => !["invalid", "conflict", "unchanged"].includes(r.result)).length;
  const choose = (f: File | undefined) => {
    setFile(f ?? null);
    run.reset();
    if (f) run.mutate({ f });
  };
  return (
    <Dialog open wide onClose={onClose} title={t("hr.csv")}>
      <div className="space-y-3">
        <p className="text-sm text-muted">{t("hr.csvHint")}</p>
        <p className="font-mono text-xs break-all text-muted">event_id;kind;employee_id;last_name;first_name;middle_name;department;position;room;manager_id;date;end_date;temporary;cancelled</p>
        <input type="file" accept=".csv,text/csv" className="text-sm" aria-label={t("hr.csv")} onClick={(e) => (e.currentTarget.value = "")} onChange={(e) => choose(e.target.files?.[0])} />
        {run.isPending && <Spinner />}
        {/* Изменённый на диске файл браузер не читает: выбрать его нужно заново. */}
        {run.error instanceof ApiError && <ErrorBox error={run.error} />}
        {(run.data ? !run.data.applied && run.variables.confirm !== undefined : run.error && !(run.error instanceof ApiError)) && (
          <p className="text-sm text-bad">{t("hr.csvChanged")}</p>
        )}
        {run.data?.applied && <p className="text-sm text-ok">{t("hr.csvDone")}</p>}
        {rows.length > 0 && (
          <div className="max-h-80 overflow-auto rounded-lg border border-line">
            <table className="w-full text-xs">
              <thead className="border-b border-line text-left text-muted">
                <tr>
                  <th className="px-2 py-1 font-medium">#</th>
                  <th className="px-2 py-1 font-medium">{t("hr.event")}</th>
                  <th className="px-2 py-1 font-medium">{t("hr.employee")}</th>
                  <th className="px-2 py-1 font-medium">{t("hr.date")}</th>
                  <th className="px-2 py-1 font-medium">{t("hr.resultLabel")}</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((r) => (
                  <tr key={r.line} className="border-b border-line align-top last:border-0">
                    <td className="px-2 py-1 text-muted">{r.line}</td>
                    <td className="px-2 py-1">
                      {r.kind ? dyn(t, `hr.kind.${r.kind}`) : ""} <span className="font-mono text-muted">{r.event_id}</span>
                    </td>
                    <td className="px-2 py-1">{r.name}</td>
                    <td className="px-2 py-1">{r.date}</td>
                    <td className="px-2 py-1">
                      <Badge tone={resultTone[r.result] ?? "bad"}>{dyn(t, `hr.result.${r.result}`)}</Badge>
                      {r.message && <div className="text-bad">{r.message}</div>}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.close")}</Button>
          <Button variant="primary" disabled={run.isPending || !file || !run.data || good === 0 || !!run.data?.applied} onClick={() => file && run.mutate({ f: file, confirm: run.data?.hash ?? "" })}>
            {t("hr.csvApply", { n: good })}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}
