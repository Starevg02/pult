// «Мои доступы» и «Согласования»: что запрошено, решения владельцев ресурсов, выдача и отзыв (робот исполнения).
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type AccessEventView, type AccessRequestView, type ChangeApprovalItem, type OperationView } from "../../api/client";
import { can, useMe, useModule } from "../../session";
import { formatDate } from "../../format";
import { Badge, Button, Card, Dialog, Empty, ErrorBox, Field, Input, PageHeader, Spinner } from "../../ui";
import { accessTone, groupName, KIND_KEY, localDay, todayLocal, untilIso } from "../helpdesk/directoryUtil";
import { Delivery, StepActions } from "./Delivery";
import { ReconciliationLink } from "./ReconciliationPage";
import { dyn } from "../helpdesk/helpdeskUtil";
import { TicketLink } from "../helpdesk/parts";
import { ChangeApprovals } from "../helpdesk/ItilPages";
import { ScenarioApprovals } from "../helpdesk/scenarios";
import { useScenarioApprovals } from "../helpdesk/scenarioUtil";

function Status({ r }: { r: AccessRequestView }) {
  const { t } = useTranslation();
  return <Badge tone={accessTone[r.status] ?? "muted"}>{dyn(t, `access.status.${r.status}`)}</Badge>;
}

/** «Забрать доступ» с комментарием. */
function RevokeButton({ r, onDone }: { r: AccessRequestView; onDone: () => void }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [comment, setComment] = useState("");
  const revoke = useMutation({
    meta: { toast: t("access.revokeQueued") },
    mutationFn: () => ok(api.POST("/api/helpdesk/access/{id}/revoke", { params: { path: { id: r.id } }, body: { comment: comment.trim() || null } })),
    onSuccess: () => {
      setOpen(false);
      onDone();
    },
  });
  if (r.status !== "done" || r.delivery) return null;
  return (
    <>
      <Button className="px-2 py-0.5 text-xs" variant="danger" onClick={() => setOpen(true)}>
        {t("access.revoke")}
      </Button>
      <Dialog open={open} onClose={() => setOpen(false)} title={t("access.revoke")}>
        <p className="text-sm">{t("access.revokeConfirm", { resource: r.resource_name, person: r.person_name ?? "—" })}</p>
        <Field label={t("access.comment")}>
          <Input value={comment} maxLength={2000} onChange={(e) => setComment(e.target.value)} />
        </Field>
        {revoke.error && <ErrorBox error={revoke.error} />}
        <div className="mt-4 flex justify-end gap-2">
          <Button onClick={() => setOpen(false)}>{t("common.cancel")}</Button>
          <Button variant="danger" disabled={revoke.isPending} onClick={() => revoke.mutate()}>
            {t("access.revoke")}
          </Button>
        </div>
      </Dialog>
    </>
  );
}

/** Текст из `details.message` события, если есть. */
function message(d: unknown): string | null {
  const m = (d as { message?: unknown } | null)?.message;
  return typeof m === "string" ? m : null;
}

/** История выдачи по запросу. */
function History({ id }: { id: string }) {
  const { t, i18n } = useTranslation();
  const q = useQuery({
    queryKey: ["access-history", id],
    queryFn: () => ok<AccessEventView[]>(api.GET("/api/helpdesk/access/{id}/history", { params: { path: { id } } })),
  });
  if (q.error) return <ErrorBox error={q.error} />;
  if (!q.data) return <Spinner rows={2} />;
  if (q.data.length === 0) return <div className="text-xs text-muted">{t("access.historyEmpty")}</div>;
  return (
    <ul className="space-y-1 text-xs">
      {q.data.map((e) => (
        <li key={e.id} className="flex flex-wrap gap-2">
          <span className="text-muted">{formatDate(e.created_at, i18n.language)}</span>
          <span className="font-medium">{dyn(t, `access.event.${e.action}`)}</span>
          <span className="text-muted">{e.robot ? t("access.robot") : (e.by_name ?? "")}</span>
          {message(e.details) && <span>{message(e.details)}</span>}
        </li>
      ))}
    </ul>
  );
}

function AccessRows({ rows, owner }: { rows: AccessRequestView[]; owner?: boolean }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const [shown, setShown] = useState<string | null>(null);
  const refresh = () => {
    void qc.invalidateQueries({ queryKey: ["access-mine"] });
    void qc.invalidateQueries({ queryKey: ["access-owned"] });
  };
  return (
    <Card className="overflow-x-auto">
      <table className="w-full text-sm">
        <thead className="border-b border-line text-left text-xs text-muted">
          <tr>
            <th className="px-3 py-2 font-medium">{t("access.resource")}</th>
            {owner && <th className="px-3 py-2 font-medium">{t("access.forPerson")}</th>}
            <th className="px-3 py-2 font-medium">{t("access.ticket")}</th>
            <th className="px-3 py-2 font-medium">{t("access.statusLabel")}</th>
            <th className="px-3 py-2 font-medium">{t("access.granted")}</th>
            <th className="px-3 py-2 font-medium" />
          </tr>
        </thead>
        <tbody>
          {rows.map((r) => (
            <tr key={r.id} className="border-b border-line align-top last:border-0">
              <td className="px-3 py-2">
                <div className="font-medium">{r.resource_name}</div>
                <div className="text-xs text-muted">{dyn(t, `access.kind.${r.resource_kind}`)}</div>
                {shown === r.id && (
                  <div className="mt-2">
                    <History id={r.id} />
                  </div>
                )}
              </td>
              {owner && <td className="px-3 py-2">{r.person_name ?? "—"}</td>}
              <td className="px-3 py-2">
                <TicketLink number={r.ticket_number} className="font-mono text-xs text-accent">
                  #{r.ticket_number}
                </TicketLink>
              </td>
              <td className="px-3 py-2">
                <Status r={r} />
                <Delivery r={r} />
                {r.decision_comment && <div className="mt-1 text-xs text-muted">{r.decision_comment}</div>}
              </td>
              <td className="px-3 py-2 whitespace-nowrap">{r.granted_at ? formatDate(r.granted_at, i18n.language) : "—"}</td>
              <td className="space-x-1 px-3 py-2 text-right whitespace-nowrap">
                <Button className="px-2 py-0.5 text-xs" variant="ghost" onClick={() => setShown(shown === r.id ? null : r.id)}>
                  {t("access.history")}
                </Button>
                <RevokeButton r={r} onDone={refresh} />
                <StepActions r={r} engineer={false} onDone={refresh} />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </Card>
  );
}

export function MyAccessPage() {
  const { t } = useTranslation();
  const q = useQuery({ queryKey: ["access-mine"], queryFn: () => ok<AccessRequestView[]>(api.GET("/api/helpdesk/access/mine")) });
  return (
    <div className="mx-auto max-w-5xl">
      <PageHeader title={t("access.mine")}>
        <ReconciliationLink />
        <Link to="/tickets/new">
          <Button variant="primary">{t("access.request")}</Button>
        </Link>
      </PageHeader>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && q.data.length === 0 && <Empty>{t("access.mineEmpty")}</Empty>}
      {q.data && q.data.length > 0 && <AccessRows rows={q.data} />}
    </div>
  );
}

export function ApprovalsPage() {
  const { t } = useTranslation();
  const q = useQuery({ queryKey: ["approvals"], queryFn: () => ok<AccessRequestView[]>(api.GET("/api/helpdesk/approvals")) });
  const owned = useQuery({ queryKey: ["access-owned"], queryFn: () => ok<AccessRequestView[]>(api.GET("/api/helpdesk/access/owned")) });
  const pending = q.data?.filter((r) => r.status === "pending") ?? [];
  const decided = q.data?.filter((r) => r.status !== "pending") ?? [];
  const changes = useQuery({ queryKey: ["change-approvals"], queryFn: () => ok<ChangeApprovalItem[]>(api.GET("/api/helpdesk/change-approvals")) });
  const me = useMe().data;
  const directory = useModule("directory");
  const accounts = useQuery({
    queryKey: ["directory-approvals"],
    queryFn: () => ok<OperationView[]>(api.GET("/api/directory/approvals")),
    enabled: directory && (can(me, "directory.user.create") || can(me, "directory.group.manage") || can(me, "directory.user.offboard")),
  });
  const steps = useScenarioApprovals();
  return (
    <div className="mx-auto max-w-5xl space-y-4">
      <PageHeader title={t("access.approvals")}>
        <ReconciliationLink />
      </PageHeader>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && pending.length === 0 && changes.data?.every((c) => c.status !== "pending") && !accounts.data?.length && !steps.data?.length && <Empty>{t("access.approvalsEmpty")}</Empty>}
      <ChangeApprovals />
      <ScenarioApprovals />
      {accounts.data && accounts.data.length > 0 && (
        <section className="space-y-2">
          <h2 className="text-sm font-semibold text-muted">{t("createAccount.approvals")}</h2>
          {accounts.data.map((o) => (
            <AccountApprovalCard key={o.id} o={o} own={o.requested_by === me?.user_id} />
          ))}
        </section>
      )}
      {pending.map((r) => (
        <ApprovalCard key={r.id} r={r} />
      ))}
      {owned.data && owned.data.length > 0 && (
        <section>
          <h2 className="mb-2 text-sm font-semibold text-muted">{t("access.owned")}</h2>
          <p className="mb-2 text-xs text-muted">{t("access.ownedHint")}</p>
          <AccessRows rows={owned.data} owner />
        </section>
      )}
      {decided.length > 0 && (
        <section>
          <h2 className="mb-2 text-sm font-semibold text-muted">{t("access.decidedByMe")}</h2>
          <Card>
            <ul className="divide-y divide-line text-sm">
              {decided.map((r) => (
                <li key={r.id} className="flex flex-wrap items-center gap-2 px-3 py-2">
                  <TicketLink number={r.ticket_number} className="font-mono text-xs text-accent">
                    #{r.ticket_number}
                  </TicketLink>
                  <span className="min-w-0 flex-1 truncate">
                    {r.resource_name} · {r.person_name ?? "—"}
                  </span>
                  <Status r={r} />
                </li>
              ))}
            </ul>
          </Card>
        </section>
      )}
    </div>
  );
}

/** Создание учётки AD, создание или удаление группы ждёт решения второго человека (запросивший сам не согласует). */
function AccountApprovalCard({ o, own }: { o: OperationView; own: boolean }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const [comment, setComment] = useState("");
  const decide = useMutation({
    mutationFn: (approve: boolean) => ok(api.POST("/api/directory/operations/{id}/decision", { params: { path: { id: o.id } }, body: { approve, comment: comment.trim() || null } })),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: ["directory-approvals"] });
      void qc.invalidateQueries({ queryKey: ["notifications"] });
    },
  });
  const params = o.params as
    | { create?: { groups?: string[]; attributes?: Record<string, string> }; group?: { category?: string; scope?: string; description?: string }; offboard?: { date?: string; description?: string; archive_ou?: string } }
    | null
    | undefined;
  const leaving = params?.offboard;
  const spec = params?.create;
  const group = params?.group;
  return (
    <Card className="p-4">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium">{dyn(t, `directory.kind.${KIND_KEY[o.kind] ?? "unknown"}`)}</span>
        <span className="font-mono text-sm">{o.login}</span>
        {o.ticket_number != null && (
          <span className="ml-auto">
            <TicketLink number={o.ticket_number} className="font-mono text-xs text-accent">
              #{o.ticket_number}
            </TicketLink>
          </span>
        )}
      </div>
      {o.for_person_name && (
        <div className="mt-1 text-sm">
          {t("createAccount.forPerson")}: <span className="font-medium">{o.for_person_name}</span>
          {o.for_person_department && <span className="text-muted"> · {o.for_person_department}</span>}
        </div>
      )}
      <div className="mt-1 font-mono text-xs break-all text-muted">{o.target_dn}</div>
      {group && (
        <div className="text-xs text-muted">
          {[group.category && dyn(t, `groups.category.${group.category}`), group.scope && dyn(t, `groups.scope.${group.scope}`), group.description].filter(Boolean).join(" · ")}
        </div>
      )}
      {o.kind === "group.delete" && <p className="mt-1 text-xs text-bad">{t("groups.deleteApprovalHint")}</p>}
      {leaving && (
        <div className="mt-1 space-y-0.5 text-xs">
          <div>{t("directory.offboardDescription", { description: leaving.description ?? "" })}</div>
          <div className="font-mono break-all text-muted">{t("directory.offboardArchive", { ou: leaving.archive_ou ?? "" })}</div>
          <p className="text-bad">{t("directory.offboardApprovalHint")}</p>
        </div>
      )}
      {spec?.groups && spec.groups.length > 0 && (
        <div className="text-xs text-muted">
          {t("createAccount.groups")}: {spec.groups.map(groupName).join(", ")}
        </div>
      )}
      {spec?.attributes && Object.keys(spec.attributes).length > 0 && (
        <div className="text-xs text-muted">
          {Object.entries(spec.attributes)
            .map(([k, v]) => `${dyn(t, `directory.attr.${k}`)}: ${v}`)
            .join(" · ")}
        </div>
      )}
      <div className="mt-1 text-sm">{o.basis}</div>
      <div className="text-xs text-muted">
        {o.requested_by_name ?? ""} {formatDate(o.created_at, i18n.language)}
      </div>
      {own ? (
        <p className="mt-2 text-xs text-muted">{t("createAccount.ownApproval")}</p>
      ) : (
        <div className="mt-3 flex flex-wrap items-end gap-2">
          <Input className="min-w-48 flex-1" value={comment} maxLength={2000} onChange={(e) => setComment(e.target.value)} placeholder={t("access.comment")} />
          <Button variant="primary" onClick={() => decide.mutate(true)} disabled={decide.isPending}>
            {t("access.approve")}
          </Button>
          <Button variant="danger" onClick={() => decide.mutate(false)} disabled={decide.isPending}>
            {t("access.reject")}
          </Button>
        </div>
      )}
      {decide.error && <ErrorBox error={decide.error} />}
    </Card>
  );
}

function ApprovalCard({ r }: { r: AccessRequestView }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const [comment, setComment] = useState("");
  // Дата — по местному времени (как её выбирал заявитель), не по UTC.
  const [until, setUntil] = useState(r.expires_at ? localDay(r.expires_at) : "");
  const decide = useMutation({
    mutationFn: (approve: boolean) =>
      ok(
        api.POST("/api/helpdesk/approvals/{id}", {
          params: { path: { id: r.id } },
          // Дату стёрли — согласовать бессрочно (снять срок из заявки).
          body: { approve, comment: comment.trim() || null, expires_at: approve ? untilIso(until) : null, clear_expiry: approve && !until && !!r.expires_at },
        }),
      ),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: ["approvals"] });
      void qc.invalidateQueries({ queryKey: ["access-owned"] });
      void qc.invalidateQueries({ queryKey: ["notifications"] });
    },
  });
  return (
    <Card className="p-4">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium">{r.resource_name}</span>
        <span className="text-xs text-muted">{dyn(t, `access.kind.${r.resource_kind}`)}</span>
        <span className="ml-auto">
          <TicketLink number={r.ticket_number} className="font-mono text-xs text-accent">
            #{r.ticket_number}
          </TicketLink>
        </span>
      </div>
      <div className="mt-1 text-sm">
        {t("access.forPerson")}: <span className="font-medium">{r.person_name ?? "—"}</span>
      </div>
      <div className="text-sm text-muted">{r.ticket_title}</div>
      {r.sent_at && (
        <div className="text-xs text-muted">
          {t("access.sentAt")}: {formatDate(r.sent_at, i18n.language)}
        </div>
      )}
      <div className="mt-3 flex flex-wrap items-end gap-2">
        <Input className="min-w-48 flex-1" value={comment} maxLength={2000} onChange={(e) => setComment(e.target.value)} placeholder={t("access.comment")} />
        <label className="text-xs text-muted">
          {t("access.untilOptional")}
          <Input type="date" className="mt-1 block" value={until} min={todayLocal()} onChange={(e) => setUntil(e.target.value)} />
        </label>
        <Button variant="primary" onClick={() => decide.mutate(true)} disabled={decide.isPending}>
          {t("access.approve")}
        </Button>
        <Button variant="danger" onClick={() => decide.mutate(false)} disabled={decide.isPending}>
          {t("access.reject")}
        </Button>
      </div>
      {decide.error && <ErrorBox error={decide.error} />}
    </Card>
  );
}
