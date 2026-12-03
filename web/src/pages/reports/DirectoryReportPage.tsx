// Отчёт «Изменения AD»: операции каталога за период — кто, что, с чем, чем кончилось; выгрузка CSV.
// Доступ — `directory.report` или `directory.manage` (сервер проверяет сам).
import { useMutation, useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { api, download, ok, type AdChangesReport, type OperationKind } from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe, useModule } from "../../session";
import { Badge, Button, Card, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { KIND_KEY, useAdReportAllowed } from "../helpdesk/directoryUtil";
import { dyn, type Tone } from "../helpdesk/helpdeskUtil";
import { RevertButton, RevertInfo } from "../helpdesk/revert";

const PAGE = 100;

// Дата по местному времени: toISOString дал бы дату UTC.
const iso = (d: Date) => `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;

const outcomeTone: Record<string, Tone> = { done: "ok", unchanged: "muted", failed: "bad", approval: "accent", rejected: "bad", pending: "accent" };

/** Вкладки раздела «Отчёты»: Helpdesk и «Изменения AD» — какие доступны. */
export function ReportTabs({ current }: { current: "helpdesk" | "directory" }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const helpdesk = useModule("helpdesk") && can(me, "helpdesk.reports");
  const directory = useAdReportAllowed();
  if (!(helpdesk && directory)) return null;
  const tab = (active: boolean) => `rounded-lg px-3 py-1.5 text-sm ${active ? "bg-ink font-medium text-paper" : "border border-line-strong"}`;
  return (
    <div className="mb-4 flex flex-wrap gap-2">
      <Link to="/reports" className={tab(current === "helpdesk")}>
        {t("adReport.tabHelpdesk")}
      </Link>
      <Link to="/reports/directory" className={tab(current === "directory")}>
        {t("adReport.title")}
      </Link>
    </div>
  );
}

function Stat({ label, value }: { label: string; value: number }) {
  return (
    <Card className="p-3">
      <div className="text-xs text-muted">{label}</div>
      <div className="mt-1 text-2xl font-semibold tabular-nums">{value}</div>
    </Card>
  );
}

/** Страница отчёта; доступ проверяет маршрут ([`useAdReportAllowed`]) и сервер. */
export function DirectoryReportPage() {
  const { t, i18n } = useTranslation();
  const helpdesk = useModule("helpdesk");
  const [from, setFrom] = useState(() => {
    const d = new Date();
    return iso(new Date(d.getFullYear(), d.getMonth(), d.getDate() - 29, 12));
  });
  const [to, setTo] = useState(() => iso(new Date()));
  const [requester, setRequester] = useState("");
  const [kind, setKind] = useState("");
  const [ouText, setOuText] = useState("");
  const [ou, setOu] = useState("");
  const [ticket, setTicket] = useState("");
  const [offset, setOffset] = useState(0);
  // Запрос — после паузы в наборе DN: недописанный DN — ошибка.
  useEffect(() => {
    const id = setTimeout(() => {
      setOu(ouText.trim());
      setOffset(0);
    }, 500);
    return () => clearTimeout(id);
  }, [ouText]);
  const n = Number.parseInt(ticket, 10);
  const ticketNumber = Number.isFinite(n) && n > 0 ? n : undefined;
  const filters = {
    from,
    to,
    ...(requester ? { requester } : {}),
    ...(kind ? { kind } : {}),
    ...(ou ? { ou } : {}),
    ...(ticketNumber ? { ticket: ticketNumber } : {}),
  };
  const r = useQuery({
    queryKey: ["ad-changes", filters, offset],
    queryFn: () => ok<AdChangesReport>(api.GET("/api/directory/report", { params: { query: { ...filters, offset, limit: PAGE } } })),
  });
  const csvUrl = `/api/directory/report.csv?${new URLSearchParams(Object.fromEntries(Object.entries(filters).map(([k, v]) => [k, String(v)])))}`;
  const csv = useMutation({ mutationFn: () => download(csvUrl, "pult-ad-changes.csv") });
  const set = (f: (v: string) => void) => (v: string) => {
    f(v);
    setOffset(0);
  };
  const s = r.data?.summary;
  const kinds = Object.keys(KIND_KEY) as OperationKind[];
  return (
    <div>
      <PageHeader title={t("adReport.title")}>
        {helpdesk && (
          <Link to="/admin/ad-triggers" className="text-sm text-accent hover:underline">
            {t("admin.menu.adTriggers")}
          </Link>
        )}
        <Button disabled={csv.isPending} onClick={() => csv.mutate()}>
          CSV
        </Button>
      </PageHeader>
      <ReportTabs current="directory" />
      <div className="mb-4 flex flex-wrap items-end gap-3">
        <Field label={t("reports.from")}>
          <Input type="date" value={from} onChange={(e) => set(setFrom)(e.target.value)} />
        </Field>
        <Field label={t("reports.to")}>
          <Input type="date" value={to} onChange={(e) => set(setTo)(e.target.value)} />
        </Field>
        <Field label={t("adReport.requester")}>
          <Select value={requester} onChange={(e) => set(setRequester)(e.target.value)}>
            <option value="">{t("adReport.anyone")}</option>
            <option value="robot">{t("adReport.robot")}</option>
            {r.data?.requesters.map((x) => (
              <option key={x.id} value={x.id}>
                {x.name}
              </option>
            ))}
          </Select>
        </Field>
        <Field label={t("adReport.kind")}>
          <Select value={kind} onChange={(e) => set(setKind)(e.target.value)}>
            <option value="">{t("adReport.anyKind")}</option>
            {kinds.map((k) => (
              <option key={k} value={k}>
                {dyn(t, `directory.kind.${KIND_KEY[k]}`)}
              </option>
            ))}
          </Select>
        </Field>
        <Field label={t("adReport.ou")}>
          <Input value={ouText} placeholder="OU=Users,DC=corp,DC=local" onChange={(e) => setOuText(e.target.value)} />
        </Field>
        <Field label={t("adReport.ticket")}>
          <Input inputMode="numeric" value={ticket} className="w-28" onChange={(e) => set(setTicket)(e.target.value.replace(/\D/g, ""))} />
        </Field>
      </div>
      {csv.error ? <ErrorBox error={csv.error} /> : null}
      {r.error ? (
        <ErrorBox error={r.error} />
      ) : !r.data || !s ? (
        <Spinner />
      ) : (
        <div className="space-y-4">
          <div className="grid grid-cols-2 gap-3 md:grid-cols-4 xl:grid-cols-7">
            <Stat label={t("adReport.total")} value={s.total} />
            <Stat label={t("adReport.outcome.done")} value={s.done} />
            <Stat label={t("adReport.outcome.unchanged")} value={s.unchanged} />
            <Stat label={t("adReport.outcome.failed")} value={s.failed} />
            <Stat label={t("adReport.outcome.approval")} value={s.approval} />
            <Stat label={t("adReport.outcome.pending")} value={s.pending} />
            <Stat label={t("adReport.outcome.rejected")} value={s.rejected} />
          </div>
          <Card className="overflow-x-auto p-3">
            {r.data.rows.length === 0 ? (
              <p className="text-sm text-muted">{t("adReport.empty")}</p>
            ) : (
              <table className="w-full text-sm">
                <thead className="text-left text-xs text-muted">
                  <tr>
                    <th className="py-1 pr-2 font-normal">№</th>
                    <th className="py-1 pr-2 font-normal">{t("adReport.when")}</th>
                    <th className="py-1 pr-2 font-normal">{t("adReport.kind")}</th>
                    <th className="py-1 pr-2 font-normal">{t("adReport.object")}</th>
                    <th className="py-1 pr-2 font-normal">{t("adReport.requester")}</th>
                    <th className="py-1 pr-2 font-normal">{t("adReport.ticket")}</th>
                    <th className="py-1 font-normal">{t("adReport.result")}</th>
                  </tr>
                </thead>
                <tbody>
                  {r.data.rows.map((o) => (
                    <tr key={o.id} className="border-t border-line align-top">
                      <td className="py-1 pr-2 tabular-nums">{o.number}</td>
                      <td className="py-1 pr-2 whitespace-nowrap">{formatDate(o.created_at, i18n.language)}</td>
                      <td className="py-1 pr-2">{dyn(t, `directory.kind.${KIND_KEY[o.kind] ?? "unknown"}`)}</td>
                      <td className="max-w-xs py-1 pr-2">
                        <div className="font-mono text-xs">{o.login}</div>
                        <div className="truncate font-mono text-xs text-muted" title={o.dn}>
                          {o.dn}
                        </div>
                        {o.group_dn && (
                          <div className="truncate font-mono text-xs text-muted" title={o.group_dn}>
                            {o.group_dn}
                          </div>
                        )}
                      </td>
                      <td className="py-1 pr-2">{o.requested_by_name ?? ""}</td>
                      <td className="py-1 pr-2">
                        {o.ticket_number != null && (
                          <Link to="/tickets/$number" params={{ number: String(o.ticket_number) }} className="text-accent hover:underline">
                            #{o.ticket_number}
                          </Link>
                        )}
                      </td>
                      <td className="py-1">
                        <Badge tone={outcomeTone[o.outcome] ?? "muted"}>{dyn(t, `adReport.outcome.${o.outcome}`)}</Badge>
                        <div className="text-xs text-muted">{o.basis}</div>
                        {o.error && <div className="text-xs text-bad">{o.error}</div>}
                        <RevertInfo o={o} />
                        <RevertButton o={o} />
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )}
          </Card>
          {r.data.total > PAGE && (
            <div className="flex items-center justify-end gap-2 text-sm">
              <span className="text-muted">{t("adReport.page", { from: offset + 1, to: Math.min(offset + PAGE, r.data.total), total: r.data.total })}</span>
              <Button disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
                ←
              </Button>
              <Button disabled={offset + PAGE >= r.data.total} onClick={() => setOffset(offset + PAGE)}>
                →
              </Button>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
