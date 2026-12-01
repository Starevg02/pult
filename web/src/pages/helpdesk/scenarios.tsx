// Сценарии робота в заявке (ADR-0008, Р2): запуск с предпросмотром, шаги, «Продолжить» и «Отменить»,
// согласования шагов, временный пароль новой учётки — исполнителю пункта.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type NamedRef, type RunView, type Scenario, type ScenarioApproval, type StepPreview, type StepView, type TicketDetail } from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, Card, CopyButton, ErrorBox, Field, Input, Select } from "../../ui";
import { dyn, type Tone } from "./helpdeskUtil";
import { TicketLink } from "./parts";
import { kindLabel, SCENARIO_MANAGE, SCENARIO_RUN, useScenarioApprovals } from "./scenarioUtil";


const runTone: Record<string, Tone> = { running: "accent", waiting: "accent", stopped: "bad", failed: "bad", done: "ok", cancelled: "muted" };
const stepTone: Record<string, Tone> = { queued: "muted", running: "accent", waiting: "accent", done: "ok", failed: "bad", cancelled: "muted", skipped: "muted" };

function useRefresh(n: number) {
  const qc = useQueryClient();
  return () => {
    void qc.invalidateQueries({ queryKey: ["ticket-scenarios", n] });
    void qc.invalidateQueries({ queryKey: ["ticket", n] });
    void qc.invalidateQueries({ queryKey: ["scenario-approvals"] });
  };
}

/** Предпросмотр шагов: что сделает робот, предупреждения, массовые шаги. */
export function PreviewList({ rows }: { rows: StepPreview[] }) {
  const { t } = useTranslation();
  return (
    <ol className="space-y-2 text-sm">
      {rows.map((s) => (
        <li key={s.position} className="rounded-lg border border-line p-2">
          <div className="flex flex-wrap items-center gap-2">
            <span className="font-medium">
              {s.position}. {s.title || kindLabel(t, s.kind)}
            </span>
            {s.mass && <Badge tone="accent">{t("scenario.mass", { n: s.objects })}</Badge>}
          </div>
          {s.summary.map((x, i) => (
            <div key={i} className="text-xs text-muted">
              {x}
            </div>
          ))}
          {s.warnings.map((x, i) => (
            <div key={i} className="text-xs text-bad">
              {x}
            </div>
          ))}
        </li>
      ))}
    </ol>
  );
}

function Decide({ step, n }: { step: StepView; n: number }) {
  const { t } = useTranslation();
  const refresh = useRefresh(n);
  const [comment, setComment] = useState("");
  const decide = useMutation({
    mutationFn: (approve: boolean) => ok(api.POST("/api/helpdesk/scenario-steps/{id}/decide", { params: { path: { id: step.id } }, body: { approve, comment: comment.trim() || null } })),
    onSuccess: refresh,
  });
  return (
    <div className="mt-1 space-y-1">
      <Input aria-label={t("scenario.comment")} placeholder={t("scenario.comment")} value={comment} onChange={(e) => setComment(e.target.value)} />
      <div className="flex gap-2">
        <Button variant="primary" disabled={decide.isPending} onClick={() => decide.mutate(true)}>
          {t("scenario.approve")}
        </Button>
        <Button variant="danger" disabled={decide.isPending} onClick={() => decide.mutate(false)}>
          {t("scenario.reject")}
        </Button>
      </div>
      {decide.error && <ErrorBox error={decide.error} />}
    </div>
  );
}

function Password({ step }: { step: StepView }) {
  const { t } = useTranslation();
  const reveal = useMutation({
    mutationFn: () => ok<{ password: string }>(api.POST("/api/helpdesk/scenario-steps/{id}/password", { params: { path: { id: step.id } } })),
  });
  if (reveal.data)
    return (
      <div className="mt-1 rounded-lg border border-line p-2">
        <div className="flex items-center gap-2">
          <span className="font-mono text-base select-all">{reveal.data.password}</span>
          <CopyButton value={reveal.data.password} label={t("common.copy")} />
        </div>
        <p className="mt-1 text-xs text-muted">{t("scenario.passwordOnce")}</p>
      </div>
    );
  return (
    <>
      <Button className="mt-1" disabled={reveal.isPending} onClick={() => reveal.mutate()}>
        {t("scenario.showPassword")}
      </Button>
      {reveal.error && <ErrorBox error={reveal.error} />}
    </>
  );
}

function Step({ s, n }: { s: StepView; n: number }) {
  const { t, i18n } = useTranslation();
  const awaiting = s.status === "waiting" && s.approval === "pending";
  // Кнопки решения — тому, кто может решать (второй инженер, руководитель, владелец ресурса): список считает сервер.
  const mine = useScenarioApprovals(awaiting);
  const decides = awaiting && !!mine.data?.some((a) => a.step_id === s.id);
  return (
    <li className="py-1">
      <div className="flex flex-wrap items-center gap-2">
        <span className="min-w-0 flex-1">
          {s.position}. {s.title || kindLabel(t, s.kind)}
        </span>
        <Badge tone={stepTone[s.status] ?? "muted"}>{dyn(t, `scenario.stepStatus.${s.status}`)}</Badge>
      </div>
      {awaiting && s.approver_kind && <div className="text-xs text-muted">{t(`scenario.approvalBy.${s.approver_kind}` as never, { name: s.approver_name ?? "" }) as string}</div>}
      {s.decided_by_name && (
        <div className="text-xs text-muted">
          {t("scenario.decided", { name: s.decided_by_name })}
          {s.decision_comment ? ` · ${s.decision_comment}` : ""}
        </div>
      )}
      {s.status === "waiting" && s.wait_until && <div className="text-xs text-muted">{t("scenario.waitUntil", { date: formatDate(s.wait_until, i18n.language) })}</div>}
      {s.error && <div className="text-xs text-bad">{s.error}</div>}
      {decides && <Decide step={s} n={n} />}
      {s.password && <Password step={s} />}
      {s.password_expired && <div className="text-xs text-bad">{t("scenario.passwordExpired")}</div>}
    </li>
  );
}

function Run({ run, n, open }: { run: RunView; n: number; open: boolean }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const refresh = useRefresh(n);
  const canRun = can(me, SCENARIO_RUN);
  const resume = useMutation({
    mutationFn: () => ok(api.POST("/api/helpdesk/scenario-runs/{id}/resume", { params: { path: { id: run.id } } })),
    onSuccess: refresh,
  });
  const cancel = useMutation({
    mutationFn: () => ok(api.POST("/api/helpdesk/scenario-runs/{id}/cancel", { params: { path: { id: run.id } } })),
    onSuccess: refresh,
  });
  const active = ["running", "waiting", "stopped"].includes(run.status);
  return (
    <div className="mt-2 rounded-lg border border-line p-2">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium">{run.scenario_name}</span>
        <Badge tone={runTone[run.status] ?? "muted"}>{dyn(t, `scenario.status.${run.status}`)}</Badge>
      </div>
      <div className="text-xs text-muted">
        {dyn(t, `scenario.source.${run.source}`)} · {t("scenario.version", { n: run.version })}
        {run.acting_user_name && ` · ${t("scenario.actingAs", { name: run.acting_user_name })}`}
      </div>
      <ol className="mt-1 divide-y divide-line">
        {run.steps.map((s) => (
          <Step key={s.id} s={s} n={n} />
        ))}
      </ol>
      {run.status === "stopped" && <p className="mt-1 text-xs text-muted">{t("scenario.stoppedHint")}</p>}
      {canRun && active && (
        <div className="mt-2 flex flex-wrap gap-2">
          {run.status === "stopped" && open && (
            <Button variant="primary" disabled={resume.isPending} onClick={() => resume.mutate()}>
              {t("scenario.resume")}
            </Button>
          )}
          <Button variant="ghost" disabled={cancel.isPending} onClick={() => window.confirm(t("scenario.cancelConfirm")) && cancel.mutate()}>
            {t("scenario.cancel")}
          </Button>
        </div>
      )}
      {(resume.error || cancel.error) && <ErrorBox error={resume.error ?? cancel.error} />}
    </div>
  );
}

/** Запуск сценария: выбор, предпросмотр по данным заявки, подтверждение. */
function Launch({ n, onDone }: { n: number; onDone: () => void }) {
  const { t } = useTranslation();
  const refresh = useRefresh(n);
  const list = useQuery({ queryKey: ["scenarios-active"], queryFn: () => ok<NamedRef[]>(api.GET("/api/helpdesk/scenarios")) });
  const [id, setId] = useState("");
  const preview = useQuery({
    queryKey: ["scenario-preview", n, id],
    queryFn: () => ok<StepPreview[]>(api.POST("/api/helpdesk/scenarios/preview", { body: { ticket_number: n, scenario_id: id } })),
    enabled: !!id,
  });
  const start = useMutation({
    meta: { toast: t("scenario.started") },
    mutationFn: () => ok(api.POST("/api/helpdesk/tickets/{number}/scenarios", { params: { path: { number: n } }, body: { scenario_id: id } })),
    onSuccess: () => {
      refresh();
      onDone();
    },
  });
  return (
    <div className="mt-2 space-y-2">
      <Select aria-label={t("scenario.choose")} value={id} onChange={(e) => setId(e.target.value)}>
        <option value="">{t("scenario.choose")}</option>
        {list.data?.map((s) => (
          <option key={s.id} value={s.id}>
            {s.name}
          </option>
        ))}
      </Select>
      {preview.data && <PreviewList rows={preview.data} />}
      {(preview.error || start.error) && <ErrorBox error={preview.error ?? start.error} />}
      <div className="flex gap-2">
        <Button variant="primary" disabled={!preview.data || start.isPending} onClick={() => start.mutate()}>
          {t("scenario.start")}
        </Button>
        <Button variant="ghost" onClick={onDone}>
          {t("common.cancel")}
        </Button>
      </div>
    </div>
  );
}

/** Панель сценариев в карточке заявки (инженерам). */
export function ScenarioPanel({ d }: { d: TicketDetail }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const n = d.ticket.number;
  const [launch, setLaunch] = useState(false);
  const q = useQuery({
    queryKey: ["ticket-scenarios", n],
    queryFn: () => ok<RunView[]>(api.GET("/api/helpdesk/tickets/{number}/scenarios", { params: { path: { number: n } } })),
    enabled: d.can_work,
    // Идёт — часто; ждёт (согласования, даты, пункта) — реже: шаг может сдвинуться и без этой вкладки.
    refetchInterval: (query) => (query.state.data?.some((r) => r.status === "running") ? 5_000 : query.state.data?.some((r) => r.status === "waiting") ? 30_000 : false),
  });
  const open = !["resolved", "closed", "canceled"].includes(d.ticket.status);
  const canRun = can(me, SCENARIO_RUN);
  if (!d.can_work || (!q.data?.length && !(canRun && open))) return null;
  return (
    <div className="mt-3 border-t border-line pt-2 text-sm">
      <div className="mb-1 flex items-center gap-2">
        <span className="font-medium">{t("scenario.panel")}</span>
        {canRun && open && !launch && (
          <Button variant="ghost" className="ml-auto min-h-7 px-2 text-xs" onClick={() => setLaunch(true)}>
            {t("scenario.launch")}
          </Button>
        )}
      </div>
      {q.error && <ErrorBox error={q.error} />}
      {launch && <Launch n={n} onDone={() => setLaunch(false)} />}
      {q.data?.map((r) => (
        <Run key={r.id} run={r} n={n} open={open} />
      ))}
    </div>
  );
}

function ApprovalCard({ a }: { a: ScenarioApproval }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [comment, setComment] = useState("");
  const [show, setShow] = useState(false);
  const preview = useQuery({
    queryKey: ["scenario-run-preview", a.run_id],
    queryFn: () => ok<StepPreview[]>(api.GET("/api/helpdesk/scenario-runs/{id}/preview", { params: { path: { id: a.run_id } } })),
    enabled: show,
  });
  const decide = useMutation({
    mutationFn: (approve: boolean) => ok(api.POST("/api/helpdesk/scenario-steps/{id}/decide", { params: { path: { id: a.step_id } }, body: { approve, comment: comment.trim() || null } })),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: ["scenario-approvals"] });
      void qc.invalidateQueries({ queryKey: ["notifications"] });
    },
  });
  return (
    <Card className="space-y-2 p-4">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-medium">{a.scenario_name}</span>
        <span className="text-sm text-muted">
          {a.position}. {a.title || kindLabel(t, a.kind)}
        </span>
        <span className="ml-auto">
          <TicketLink number={a.ticket_number} className="font-mono text-xs text-accent">
            #{a.ticket_number}
          </TicketLink>
        </span>
      </div>
      <div className="text-sm">{a.ticket_title}</div>
      {a.text && <p className="whitespace-pre-wrap text-sm">{a.text}</p>}
      {a.acting_user_name && <div className="text-xs text-muted">{t("scenario.actingAs", { name: a.acting_user_name })}</div>}
      <Button variant="ghost" className="min-h-7 px-2 text-xs" onClick={() => setShow(!show)}>
        {t("scenario.preview")}
      </Button>
      {show && preview.data && <PreviewList rows={preview.data} />}
      <Field label={t("scenario.comment")}>
        <Input value={comment} onChange={(e) => setComment(e.target.value)} />
      </Field>
      <div className="flex gap-2">
        <Button variant="primary" disabled={decide.isPending} onClick={() => decide.mutate(true)}>
          {t("scenario.approve")}
        </Button>
        <Button variant="danger" disabled={decide.isPending} onClick={() => decide.mutate(false)}>
          {t("scenario.reject")}
        </Button>
      </div>
      {(decide.error || preview.error) && <ErrorBox error={decide.error ?? preview.error} />}
    </Card>
  );
}

export function ScenarioApprovals() {
  const { t } = useTranslation();
  const q = useScenarioApprovals();
  if (!q.data?.length) return null;
  return (
    <section className="space-y-2">
      <h2 className="text-sm font-semibold text-muted">{t("scenario.approvals")}</h2>
      <p className="text-xs text-muted">{t("scenario.approvalsHint")}</p>
      {q.data.map((a) => (
        <ApprovalCard key={a.step_id} a={a} />
      ))}
    </section>
  );
}

/**
 * Сценарий при создании заявки (шаблон, категория). Связывает тот, кто настраивает сценарии: робот действует
 * от имени автора сценария. Остальным — только название, значение сохраняется как было.
 */
export function ScenarioLink({ value, onChange }: { value: string | null | undefined; onChange: (v: string | null) => void }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const manage = can(me, SCENARIO_MANAGE);
  const list = useQuery({ queryKey: ["admin-scenarios"], queryFn: () => ok<Scenario[]>(api.GET("/api/admin/helpdesk/scenarios")), enabled: manage });
  if (!manage) return null;
  return (
    <Field label={t("scenario.linkLabel")}>
      <Select value={value ?? ""} onChange={(e) => onChange(e.target.value || null)}>
        <option value="">{t("scenario.linkNone")}</option>
        {list.data
          ?.filter((s) => s.is_active || s.id === value)
          .map((s) => (
            <option key={s.id} value={s.id}>
              {s.name}
            </option>
          ))}
      </Select>
    </Field>
  );
}
