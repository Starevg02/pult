// Каталог AD в карточке заявки: запрос доступа, учётка заявителя, операции записи.
// Любая запись в AD — с подтверждением и основанием; выполняет её сервер фоновой задачей.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type AccessRequestView, type AccountView, type OperationKind, type OperationView, type TicketDetail } from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, CopyButton, Dialog, ErrorBox, Field, Input, Select } from "../../ui";
import { Delivery, StepActions } from "../access/Delivery";
import { accessTone, groupName, KIND_KEY, KIND_PERM, useRetry } from "./directoryUtil";
import { dyn, type Tone } from "./helpdeskUtil";
import { MoveDialog, OffboardDialog } from "./offboard";
import { RevertButton, RevertInfo } from "./revert";

/** Операции над самой группой: в списке показывается её DN. */
const GROUP_OBJECT: string[] = ["group.create", "group.update", "group.delete"];

const opTone: Record<string, Tone> = { approval: "accent", queued: "muted", running: "accent", done: "ok", failed: "bad" };

const newKey = () => (globalThis.crypto?.randomUUID ? globalThis.crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`);

function Section({ title, action, children }: { title: string; action?: React.ReactNode; children: React.ReactNode }) {
  return (
    <div className="mt-3 border-t border-line pt-2 text-sm">
      <div className="mb-1 flex items-center gap-2">
        <span className="font-medium">{title}</span>
        <span className="ml-auto">{action}</span>
      </div>
      {children}
    </div>
  );
}

function useRefreshTicket(n: number) {
  const qc = useQueryClient();
  return () => {
    void qc.invalidateQueries({ queryKey: ["ticket", n] });
    void qc.invalidateQueries({ queryKey: ["ticket-access", n] });
    void qc.invalidateQueries({ queryKey: ["directory-ops", n] });
  };
}

// ------------------------------------------------------------------ Запрос доступа

export function AccessPanel({ d }: { d: TicketDetail }) {
  const { t, i18n } = useTranslation();
  const n = d.ticket.number;
  const refresh = useRefreshTicket(n);
  const q = useQuery({
    queryKey: ["ticket-access", n],
    queryFn: () => ok<AccessRequestView | null>(api.GET("/api/helpdesk/tickets/{number}/access", { params: { path: { number: n } } })),
  });
  const send = useMutation({
    mutationFn: () => ok(api.POST("/api/helpdesk/tickets/{number}/access/send", { params: { path: { number: n } } })),
    onSuccess: refresh,
  });
  const execute = useMutation({
    mutationFn: () => ok(api.POST("/api/helpdesk/tickets/{number}/access/execute", { params: { path: { number: n } } })),
    onSuccess: refresh,
  });
  const robot = useMutation({
    meta: { toast: t("access.robotQueued") },
    mutationFn: (id: string) => ok(api.POST("/api/helpdesk/access/{id}/grant", { params: { path: { id } } })),
    onSuccess: refresh,
  });
  const [confirm, setConfirm] = useState(false);
  const r = q.data;
  if (!r) return null;
  const open = !["resolved", "closed", "canceled"].includes(d.ticket.status);
  return (
    <Section title={t("access.panel")} action={<Badge tone={accessTone[r.status] ?? "muted"}>{dyn(t, `access.status.${r.status}`)}</Badge>}>
      <div className="font-medium">{r.resource_name}</div>
      <div className="text-xs text-muted">{dyn(t, `access.kind.${r.resource_kind}`)}</div>
      {r.approver_name && (
        <div className="mt-1 text-xs text-muted">
          {t("access.approver")}: {r.approver_name}
        </div>
      )}
      {r.decided_at && (
        <div className="text-xs text-muted">
          {t("access.decided")}: {r.decided_by_name ?? ""} {formatDate(r.decided_at, i18n.language)}
        </div>
      )}
      {r.decision_comment && <p className="mt-1 whitespace-pre-wrap text-xs">{r.decision_comment}</p>}
      {r.granted_at && (
        <div className="text-xs text-ok">
          {t("access.granted")}: {formatDate(r.granted_at, i18n.language)}
        </div>
      )}
      <Delivery r={r} />
      <div className="mt-2">
        <StepActions r={r} engineer={d.can_work} onDone={refresh} />
      </div>
      {d.can_work && open && (
        <div className="mt-2 flex flex-wrap gap-2">
          {(r.status === "new" || r.status === "rejected") && (
            <Button onClick={() => send.mutate()} disabled={send.isPending}>
              {t("access.send")}
            </Button>
          )}
          {r.status === "approved" && !r.delivery && (
            <Button variant="primary" onClick={() => robot.mutate(r.id)} disabled={robot.isPending}>
              {t("access.toRobot")}
            </Button>
          )}
          {r.status === "approved" && !r.delivery && r.by_group && (
            <Button onClick={() => setConfirm(true)} disabled={execute.isPending}>
              {t("access.execute")}
            </Button>
          )}
        </div>
      )}
      {(send.error || execute.error || robot.error) && <ErrorBox error={send.error ?? execute.error ?? robot.error} />}
      <Dialog open={confirm} onClose={() => setConfirm(false)} title={t("access.execute")}>
        <p className="text-sm">{t("access.executeConfirm", { resource: r.resource_name, person: r.person_name ?? "—" })}</p>
        <div className="mt-4 flex justify-end gap-2">
          <Button onClick={() => setConfirm(false)}>{t("common.cancel")}</Button>
          <Button
            variant="primary"
            disabled={execute.isPending}
            onClick={() => {
              execute.mutate();
              setConfirm(false);
            }}
          >
            {t("directory.confirm")}
          </Button>
        </div>
      </Dialog>
    </Section>
  );
}

// ------------------------------------------------------------------ Учётка заявителя

type Pending = { kind: OperationKind; key: string } | null;

export function AccountPanel({ d }: { d: TicketDetail }) {
  const { t, i18n } = useTranslation();
  const me = useMe().data;
  const person = d.ticket.requester_person_id;
  const [show, setShow] = useState(false);
  const [pending, setPending] = useState<Pending>(null);
  const [moving, setMoving] = useState<"move" | "offboard" | null>(null);
  const enabled = !!person && d.can_work && can(me, "directory.account.view");
  const q = useQuery({
    queryKey: ["ad-account", person],
    queryFn: () => ok<AccountView>(api.GET("/api/directory/persons/{id}/account", { params: { path: { id: person ?? "" } } })),
    enabled: enabled && show,
    retry: false,
  });
  if (!enabled || !person) return null;
  const a = q.data;
  const start = (kind: OperationKind) => setPending({ kind, key: newKey() });
  const allowed = (k: OperationKind) => can(me, KIND_PERM[k]);
  return (
    <Section
      title={t("directory.account")}
      action={
        !show ? (
          <Button variant="ghost" onClick={() => setShow(true)}>
            {t("directory.readAccount")}
          </Button>
        ) : (
          <Button variant="ghost" onClick={() => void q.refetch()} disabled={q.isFetching}>
            {t("directory.refresh")}
          </Button>
        )
      }
    >
      {show && q.isPending && <div className="text-xs text-muted">{t("common.loading")}</div>}
      {q.error && <ErrorBox error={q.error} />}
      {a && (
        <>
          <div className="font-mono text-xs">{a.login}</div>
          <div className="mt-1 flex flex-wrap gap-1">
            <Badge tone={a.enabled ? "ok" : "bad"}>{a.enabled ? t("directory.enabled") : t("directory.disabled")}</Badge>
            {a.locked && <Badge tone="bad">{t("directory.locked")}</Badge>}
            {a.archived && <Badge tone="muted">{t("directory.archived")}</Badge>}
            {a.must_change_password && <Badge tone="accent">{t("directory.mustChange")}</Badge>}
            {a.password_never_expires && <Badge tone="accent">{t("directory.neverExpires")}</Badge>}
            {a.account_expires_at && (
              <Badge tone={new Date(a.account_expires_at) <= new Date() ? "bad" : "accent"}>
                {t("directory.accountExpires", { date: formatDate(lastDay(a.account_expires_at), i18n.language) })}
              </Badge>
            )}
          </div>
          <dl className="mt-1 space-y-0.5 text-xs text-muted">
            {a.password_last_set_at && (
              <div>
                {t("directory.passwordSet")}: {formatDate(a.password_last_set_at, i18n.language)}
              </div>
            )}
            {a.password_expires_at && (
              <div>
                {t("directory.passwordExpires")}: {formatDate(a.password_expires_at, i18n.language)}
              </div>
            )}
            {a.last_logon_at && (
              <div>
                {t("directory.lastLogon")}: {formatDate(a.last_logon_at, i18n.language)}
              </div>
            )}
            <div>{t("directory.groupsCount", { n: a.groups.length })}</div>
          </dl>
          <div className="mt-2 flex flex-wrap gap-1">
            {a.locked && allowed("user.unlock") && <Button onClick={() => start("user.unlock")}>{t("directory.kind.unlock")}</Button>}
            {!a.enabled && allowed("user.enable") && <Button onClick={() => start("user.enable")}>{t("directory.kind.enable")}</Button>}
            {allowed("user.reset_password") && <Button onClick={() => start("user.reset_password")}>{t("directory.kind.resetPassword")}</Button>}
            {allowed("group.add_member") && <Button onClick={() => start("group.add_member")}>{t("directory.kind.addMember")}</Button>}
            {allowed("group.remove_member") && a.removable_groups.length > 0 && (
              <Button onClick={() => start("group.remove_member")}>{t("directory.kind.removeMember")}</Button>
            )}
            {allowed("user.update") && a.editable_attributes.length > 0 && <Button onClick={() => start("user.update")}>{t("directory.kind.update")}</Button>}
            {allowed("user.set_flags") && <Button onClick={() => start("user.set_flags")}>{t("directory.kind.setFlags")}</Button>}
            {(a.archived ? can(me, "directory.user.restore") : allowed("user.move")) && a.move_targets.length > 0 && (
              <Button onClick={() => setMoving("move")}>{t(a.archived ? "directory.restore" : "directory.kind.move")}</Button>
            )}
            {allowed("user.offboard") && a.can_offboard && (
              <Button variant="danger" onClick={() => setMoving("offboard")}>
                {t("directory.kind.offboard")}
              </Button>
            )}
          </div>
        </>
      )}
      {pending && a && <OperationDialog d={d} person={person} account={a} pending={pending} onClose={() => setPending(null)} />}
      {moving === "move" && <MoveDialog person={person} ticket={d.ticket.number} onClose={() => setMoving(null)} />}
      {moving === "offboard" && <OffboardDialog person={person} ticket={{ number: d.ticket.number }} onClose={() => setMoving(null)} />}
    </Section>
  );
}

/** `accountExpires` — начало дня после последнего рабочего (как в ADUC «Конец дня»): последний день — на
 * календарный день раньше. Не «минус 24 часа»: при переходе на летнее время это был бы ещё предыдущий день. */
function dayBefore(expires: string): Date {
  const d = new Date(expires);
  d.setDate(d.getDate() - 1);
  return d;
}

function lastDay(expires: string): string {
  return dayBefore(expires).toISOString();
}

/** Дата `YYYY-MM-DD` для поля ввода — последний день по местному времени. */
function lastDayInput(expires: string | null | undefined): string {
  if (!expires) return "";
  const d = dayBefore(expires);
  const p = (x: number) => String(x).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

/** Последний день `YYYY-MM-DD` → момент окончания: полночь следующего дня по местному времени. */
function expiresAt(day: string): string {
  const [y = 0, m = 1, dd = 1] = day.split("-").map(Number);
  return new Date(y, m - 1, dd + 1).toISOString();
}

type Flags = { password_never_expires?: boolean; must_change_password?: boolean; account_expires?: { at: string | null } };

function OperationDialog({ d, person, account, pending, onClose }: { d: TicketDetail; person: string; account: AccountView; pending: NonNullable<Pending>; onClose: () => void }) {
  const { t } = useTranslation();
  const n = d.ticket.number;
  const refresh = useRefreshTicket(n);
  const [basis, setBasis] = useState(t("directory.basisDefault", { n }));
  const isAdd = pending.kind === "group.add_member";
  const isGroup = isAdd || pending.kind === "group.remove_member";
  const choices = isAdd ? account.addable_groups : account.removable_groups;
  const [group, setGroup] = useState(choices[0] ?? "");
  const [sure, setSure] = useState(false);
  // Правка карточки: что было и что ввели; отправляются только изменённые поля.
  const initial = Object.fromEntries(account.editable_attributes.map((k) => [k, account.attributes[k] ?? ""]));
  const [attrs, setAttrs] = useState<Record<string, string>>(initial);
  const changedAttrs = Object.fromEntries(Object.entries(attrs).filter(([k, v]) => v.trim() !== (initial[k] ?? "").trim()));
  // Флаги: то же — только то, что поменяли.
  const [neverExpires, setNeverExpires] = useState(account.password_never_expires);
  const [mustChange, setMustChange] = useState(account.must_change_password);
  const [expiry, setExpiry] = useState(lastDayInput(account.account_expires_at));
  const flags: Flags = {};
  if (neverExpires !== account.password_never_expires) flags.password_never_expires = neverExpires;
  if (mustChange !== account.must_change_password) flags.must_change_password = mustChange;
  if (expiry !== lastDayInput(account.account_expires_at)) flags.account_expires = { at: expiry ? expiresAt(expiry) : null };
  const nothing =
    (pending.kind === "user.update" && Object.keys(changedAttrs).length === 0) || (pending.kind === "user.set_flags" && Object.keys(flags).length === 0);
  const create = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/operations", {
          body: {
            kind: pending.kind,
            person_id: person,
            group_dn: isGroup ? group.trim() : null,
            attributes: pending.kind === "user.update" ? changedAttrs : {},
            flags: pending.kind === "user.set_flags" ? flags : null,
            basis: basis.trim(),
            ticket_number: n,
            idempotency_key: pending.key,
            confirm: true,
          },
        }),
      ),
    onSuccess: () => {
      refresh();
      onClose();
    },
  });
  const label = dyn(t, `directory.kind.${KIND_KEY[pending.kind]}`);
  return (
    <Dialog open onClose={onClose} title={label}>
      <div className="space-y-3 text-sm">
        <p>{t("directory.confirmText", { action: label, login: account.login })}</p>
        {pending.kind === "user.reset_password" && <p className="text-xs text-muted">{t("directory.resetHint")}</p>}
        {isGroup &&
          (choices.length > 0 ? (
            <Field label={t("directory.group")}>
              <Select value={group} onChange={(e) => setGroup(e.target.value)}>
                {choices.map((g) => (
                  <option key={g} value={g}>
                    {groupName(g)}
                  </option>
                ))}
              </Select>
              <div className="mt-1 truncate font-mono text-xs text-muted">{group}</div>
            </Field>
          ) : (
            <Field label={t("directory.groupDn")} hint={t("directory.groupDnHint")}>
              <Input value={group} onChange={(e) => setGroup(e.target.value)} placeholder="CN=…,OU=…,DC=…" />
            </Field>
          ))}
        {pending.kind === "user.update" && (
          <div className="grid gap-2">
            {account.editable_attributes.map((k) => (
              <Field key={k} label={dyn(t, `directory.attr.${k}`)} hint={k === "manager" ? t("directory.managerHint") : undefined}>
                <Input value={attrs[k] ?? ""} onChange={(e) => setAttrs({ ...attrs, [k]: e.target.value })} placeholder={k === "manager" ? "CN=…,OU=…,DC=…" : undefined} />
              </Field>
            ))}
            <p className="text-xs text-muted">{t("directory.updateHint")}</p>
          </div>
        )}
        {pending.kind === "user.set_flags" && (
          <div className="grid gap-2">
            <label className="flex items-center gap-2">
              <input type="checkbox" checked={neverExpires} onChange={(e) => setNeverExpires(e.target.checked)} />
              {t("directory.neverExpires")}
            </label>
            {neverExpires && !account.password_never_expires && <p className="text-xs text-bad">{t("directory.neverExpiresWarn")}</p>}
            <label className="flex items-center gap-2">
              <input type="checkbox" checked={mustChange} onChange={(e) => setMustChange(e.target.checked)} />
              {t("directory.mustChange")}
            </label>
            <Field label={t("directory.expiresField")} hint={t("directory.expiresHint")}>
              <div className="flex items-center gap-2">
                <Input type="date" value={expiry} onChange={(e) => setExpiry(e.target.value)} />
                {expiry && (
                  <Button variant="ghost" onClick={() => setExpiry("")}>
                    {t("directory.noExpiry")}
                  </Button>
                )}
              </div>
            </Field>
          </div>
        )}
        <Field label={t("directory.basis")}>
          <Input value={basis} maxLength={2000} onChange={(e) => setBasis(e.target.value)} />
        </Field>
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={sure} onChange={(e) => setSure(e.target.checked)} />
          {t("directory.sure")}
        </label>
        {create.error && <ErrorBox error={create.error} />}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button variant="primary" disabled={!sure || !basis.trim() || (isGroup && !group.trim()) || nothing || create.isPending} onClick={() => create.mutate()}>
            {t("directory.confirm")}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

/** Что меняла операция: атрибуты или флаги — коротко, для списка операций заявки. */
function ParamsLine({ o }: { o: OperationView }) {
  const { t, i18n } = useTranslation();
  const p = o.params as { attributes?: Record<string, string>; flags?: Flags; move_to?: { to_ou?: string }; offboard?: { description?: string } } | null | undefined;
  if (!p) return null;
  const parts: string[] = [];
  if (p.move_to?.to_ou) parts.push(t("directory.moveTarget", { ou: p.move_to.to_ou }));
  if (p.offboard?.description) parts.push(t("directory.offboardDescription", { description: p.offboard.description }));
  for (const [k, v] of Object.entries(p.attributes ?? {})) parts.push(`${dyn(t, `directory.attr.${k}`)}: ${v || "—"}`);
  const f = p.flags;
  if (f?.password_never_expires !== undefined) parts.push(`${t("directory.neverExpires")}: ${f.password_never_expires ? t("directory.yes") : t("directory.no")}`);
  if (f?.must_change_password !== undefined) parts.push(`${t("directory.mustChange")}: ${f.must_change_password ? t("directory.yes") : t("directory.no")}`);
  if (f?.account_expires) parts.push(`${t("directory.expiresField")}: ${f.account_expires.at ? formatDate(lastDay(f.account_expires.at), i18n.language) : t("directory.noExpiry")}`);
  if (parts.length === 0) return null;
  return <div className="text-xs text-muted">{parts.join(" · ")}</div>;
}

// ------------------------------------------------------------------ Пункт чек-листа с действием каталога

export function ChecklistRunDialog({ number, item, action, title, onClose }: { number: number; item: string; action: string; title: string; onClose: () => void }) {
  const { t } = useTranslation();
  const refresh = useRefreshTicket(number);
  const [login, setLogin] = useState("");
  const [group, setGroup] = useState("");
  const [sure, setSure] = useState(false);
  const isGroup = action === "directory.add_member";
  const run = useMutation({
    mutationFn: () =>
      ok(
        api.POST("/api/helpdesk/tickets/{number}/checklist/{item}/run", {
          params: { path: { number, item } },
          body: { login: login.trim(), group_dn: isGroup ? group.trim() : null },
        }),
      ),
    onSuccess: () => {
      refresh();
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={title}>
      <div className="space-y-3 text-sm">
        <Field label={t("directory.login")} hint={t("directory.loginHint")}>
          <Input autoFocus value={login} onChange={(e) => setLogin(e.target.value)} placeholder="ivanov" />
        </Field>
        {isGroup && (
          <Field label={t("directory.groupDn")} hint={t("directory.groupDnHint")}>
            <Input value={group} onChange={(e) => setGroup(e.target.value)} placeholder="CN=…,OU=…,DC=…" />
          </Field>
        )}
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={sure} onChange={(e) => setSure(e.target.checked)} />
          {t("directory.sure")}
        </label>
        {run.error && <ErrorBox error={run.error} />}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button variant="primary" disabled={!sure || !login.trim() || (isGroup && !group.trim()) || run.isPending} onClick={() => run.mutate()}>
            {t("directory.confirm")}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

// ------------------------------------------------------------------ Операции заявки

export function Operations({ d }: { d: TicketDetail }) {
  const { t, i18n } = useTranslation();
  const me = useMe().data;
  const n = d.ticket.number;
  const q = useQuery({
    queryKey: ["directory-ops", n],
    queryFn: () => ok<OperationView[]>(api.GET("/api/directory/operations", { params: { query: { ticket: n } } })),
    enabled: d.can_work && can(me, "directory.account.view"),
    refetchInterval: (s) => (s.state.data?.some((o) => o.status === "queued" || o.status === "running") ? 2000 : false),
  });
  const [shown, setShown] = useState<string | null>(null);
  const ops = q.data ?? [];
  // Операция завершилась — состояние учётки в карточке устарело: перечитать его из AD,
  // иначе после разблокировки остаются «Заблокирована» и кнопка «Разблокировать».
  const qc = useQueryClient();
  const finished = ops
    .filter((o) => o.status === "done" || o.status === "failed")
    .map((o) => o.id)
    .join(",");
  const seen = useRef<string | null>(null);
  useEffect(() => {
    if (!q.data) return;
    if (seen.current !== null && seen.current !== finished) void qc.invalidateQueries({ queryKey: ["ad-account"] });
    seen.current = finished;
  }, [finished, q.data, qc]);
  if (ops.length === 0) return null;
  return (
    <Section title={t("directory.operations")}>
      <ul className="space-y-2">
        {ops.map((o) => (
          <li key={o.id}>
            <div className="flex items-center gap-2">
              <span className="min-w-0 flex-1 truncate">
                <span className="text-xs text-muted">{t("revert.number", { n: o.number })}</span> {dyn(t, `directory.kind.${KIND_KEY[o.kind] ?? "unknown"}`)} · <span className="font-mono text-xs">{o.login}</span>
              </span>
              <Badge tone={opTone[o.status] ?? "muted"}>{dyn(t, `directory.status.${o.status}`)}</Badge>
            </div>
            {o.group_dn && <div className="truncate font-mono text-xs text-muted">{o.group_dn}</div>}
            {(o.kind === "user.create" || GROUP_OBJECT.includes(o.kind)) && <div className="truncate font-mono text-xs text-muted">{o.created_dn ?? o.target_dn}</div>}
            <ParamsLine o={o} />
            {o.approval && o.approval !== "pending" && (
              <div className="text-xs text-muted">
                {dyn(t, `directory.approval.${o.approval}`)}: {o.decided_by_name ?? ""}
                {o.decision_comment && ` · ${o.decision_comment}`}
              </div>
            )}
            <div className="text-xs text-muted">
              {o.requested_by_name ?? ""} {formatDate(o.created_at, i18n.language)}
              {o.changed === false && ` · ${t("directory.unchanged")}`}
            </div>
            <RevertInfo o={o} />
            {o.error && <div className="text-xs text-bad">{o.error}</div>}
            <RevertButton o={o} />
            {o.has_password && o.requested_by === me?.user_id && (
              <Button className="mt-1" onClick={() => setShown(o.id)}>
                {t("directory.showPassword")}
              </Button>
            )}
            {(o.kind === "user.create" || o.kind === "group.create") && o.status === "failed" && !o.reverted_by && o.approval !== "rejected" && (o.requested_by === me?.user_id || can(me, KIND_PERM[o.kind])) && (
              <RetryButton id={o.id} number={n} />
            )}
          </li>
        ))}
      </ul>
      {shown && <PasswordDialog op={shown} number={n} onClose={() => setShown(null)} />}
    </Section>
  );
}

/** Повторить неудавшееся создание учётки — с места остановки. */
function RetryButton({ id, number }: { id: string; number: number }) {
  const { t } = useTranslation();
  const retry = useRetry(id, number);
  return (
    <>
      <Button className="mt-1" onClick={() => retry.mutate()} disabled={retry.isPending}>
        {t("directory.retry")}
      </Button>
      {retry.error && <ErrorBox error={retry.error} />}
    </>
  );
}

/** Временный пароль показывается один раз: после закрытия окна его больше не получить. */
function PasswordDialog({ op, number, onClose }: { op: string; number: number; onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const reveal = useMutation({
    mutationFn: () => ok<{ password: string }>(api.POST("/api/directory/operations/{id}/password", { params: { path: { id: op } } })),
    onSettled: () => void qc.invalidateQueries({ queryKey: ["directory-ops", number] }),
  });
  const close = () => {
    reveal.reset();
    onClose();
  };
  return (
    <Dialog open onClose={close} title={t("directory.tempPassword")}>
      <div className="space-y-3 text-sm">
        <p>{t("directory.onceHint")}</p>
        {reveal.data ? (
          <div className="flex items-center gap-2 rounded-lg border border-line bg-sunken px-3 py-2">
            <span className="font-mono text-base select-all">{reveal.data.password}</span>
            <CopyButton value={reveal.data.password} label={t("common.copy")} />
          </div>
        ) : (
          <Button variant="primary" onClick={() => reveal.mutate()} disabled={reveal.isPending}>
            {t("directory.showPassword")}
          </Button>
        )}
        {reveal.error && <ErrorBox error={reveal.error} />}
        <div className="flex justify-end">
          <Button onClick={close}>{t("common.close")}</Button>
        </div>
      </div>
    </Dialog>
  );
}
