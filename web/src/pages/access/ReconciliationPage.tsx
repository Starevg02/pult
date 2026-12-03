// Сверка доступа: у кого доступ к ресурсу есть в AD, но не выдан через Pult. Владелец видит свои ресурсы, ведущий
// каталог ресурсов — все (решает сервер). AD только читается.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { api, ok, type Reconciliation } from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, Card, Empty, ErrorBox, PageHeader, Spinner } from "../../ui";
import { dyn } from "../helpdesk/helpdeskUtil";

const useReconciliation = () =>
  useQuery({ queryKey: ["access-reconciliation"], queryFn: () => ok<Reconciliation[]>(api.GET("/api/helpdesk/access/reconciliation")), staleTime: 60_000 });

/** Ссылка на сверку — тем, у кого есть свои ресурсы в ней. */
export function ReconciliationLink() {
  const { t } = useTranslation();
  const rows = useReconciliation().data ?? [];
  if (rows.length === 0) return null;
  const n = rows.reduce((sum, r) => sum + r.items.length, 0);
  return (
    <Link to="/access/reconciliation" className="text-sm text-accent hover:underline">
      {n > 0 ? t("reconcile.linkCount", { n }) : t("reconcile.title")}
    </Link>
  );
}

export function ReconciliationPage() {
  const { t } = useTranslation();
  const manage = can(useMe().data, "helpdesk.access.resources");
  const q = useReconciliation();
  return (
    <div className="mx-auto max-w-5xl space-y-4">
      <PageHeader title={t("reconcile.title")} subtitle={t("reconcile.intro")} />
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data?.length === 0 && <Empty>{t("reconcile.empty")}</Empty>}
      {q.data?.map((r) => (
        <ResourceCard key={r.resource_id} r={r} manage={manage} />
      ))}
    </div>
  );
}

function ResourceCard({ r, manage }: { r: Reconciliation; manage: boolean }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const check = useMutation({
    mutationFn: () => ok<Reconciliation>(api.POST("/api/helpdesk/access/reconciliation/{id}", { params: { path: { id: r.resource_id } } })),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["access-reconciliation"] }),
  });
  return (
    <Card className="space-y-2 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="font-medium">{r.resource_name}</h2>
        {r.status === "ok" ? (
          <Badge tone={r.items.length > 0 ? "bad" : "ok"}>{r.items.length > 0 ? t("reconcile.extra", { n: r.items.length }) : t("reconcile.clean")}</Badge>
        ) : (
          <Badge tone="muted">{r.status === "never" ? t("reconcile.never") : t("reconcile.unchecked")}</Badge>
        )}
        <span className="text-xs text-muted">
          {[manage && r.owner_name, r.checked_at && formatDate(r.checked_at, i18n.language)].filter(Boolean).join(" · ")}
        </span>
        {manage && (
          <Button className="ml-auto px-2 py-0.5 text-xs" disabled={check.isPending} onClick={() => check.mutate()}>
            {t("reconcile.check")}
          </Button>
        )}
      </div>
      {check.error && <ErrorBox error={check.error} />}
      {r.status === "unchecked" && (
        <p className="text-sm text-bad">
          {dyn(t, `reconcile.reason.${r.reason ?? "error"}`)} {r.items.length > 0 && t("reconcile.stale")}
        </p>
      )}
      {r.items.length > 0 && (
        <div className="overflow-x-auto">
          <table className="w-full text-sm">
            <tbody>
              {r.items.map((i) => (
                <tr key={i.login} className="border-t border-line">
                  <td className="py-1.5 pr-3">
                    {i.person_name ?? i.login} <span className="font-mono text-xs text-muted">{i.login}</span> {!i.enabled && <Badge>{t("reconcile.disabled")}</Badge>}
                  </td>
                  <td className="py-1.5 pr-3 text-muted">{i.department ?? ""}</td>
                  <td className="py-1.5 text-right text-xs whitespace-nowrap text-muted">{t("reconcile.since", { date: formatDate(i.first_seen_at, i18n.language) })}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {r.others > 0 && (
        <p className="text-xs text-muted">
          {t("reconcile.others", { n: r.others })} {r.other_names.join(", ")}
          {r.others > r.other_names.length && "…"}
        </p>
      )}
    </Card>
  );
}
