// Группы AD: список из зеркала, карточка группы с участниками, создание, изменение и удаление (в «OU для групп»).
// Любая запись в AD — операция с основанием и подтверждением; выполняет её сервер фоновой задачей.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type GroupItem, type GroupOptions, type GroupsRefreshed, type GroupView, type MembersPage, type NewGroupInput, type OperationView, type Person, type Principal } from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, Card, CopyButton, Dialog, Empty, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { emptyGroup, KIND_KEY, samNeeded, useRetry } from "../helpdesk/directoryUtil";
import { RevertButton, RevertInfo } from "../helpdesk/revert";
import { dyn, type Tone } from "../helpdesk/helpdeskUtil";
import { PersonPicker } from "../helpdesk/NewTicketPage";

const PAGE = 50;
const opTone: Record<string, Tone> = { approval: "accent", queued: "muted", running: "accent", done: "ok", failed: "bad" };
const newKey = () => (globalThis.crypto?.randomUUID ? globalThis.crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`);
const busy = (ops: OperationView[] | undefined) => ops?.some((o) => o.status === "queued" || o.status === "running") ?? false;

function useGroupOptions(enabled = true) {
  return useQuery({ queryKey: ["group-options"], queryFn: () => ok<GroupOptions>(api.GET("/api/directory/group-options")), enabled, retry: false });
}

export function GroupsPage() {
  const { t } = useTranslation();
  const me = useMe().data;
  const qc = useQueryClient();
  const manage = can(me, "directory.group.manage");
  const [q, setQ] = useState("");
  const [selected, setSelected] = useState<string | null>(null);
  const [created, setCreated] = useState<OperationView | null>(null);
  const [creating, setCreating] = useState(false);
  const list = useQuery({
    queryKey: ["ad-groups", q.trim()],
    queryFn: () => ok<GroupItem[]>(api.GET("/api/directory/groups", { params: { query: { q: q.trim() || null } } })),
  });
  // «Обновить из AD» — отдельный запрос (сервер пускает не чаще раза в 30 секунд), не часть ключа списка.
  const reload = useMutation({
    mutationFn: () => ok<GroupsRefreshed>(api.POST("/api/directory/groups/refresh")),
    onSuccess: () => void qc.invalidateQueries({ queryKey: ["ad-groups"] }),
  });
  const options = useGroupOptions(manage);
  const pick = (dn: string) => {
    setCreated(null);
    setSelected(dn);
  };
  return (
    <div className="mx-auto max-w-6xl space-y-4">
      <PageHeader title={t("groups.title")}>
        {(manage || can(me, "directory.manage")) && (
          <Button onClick={() => reload.mutate()} disabled={reload.isPending || list.isFetching}>
            {t("groups.refresh")}
          </Button>
        )}
        {manage && options.data && options.data.ous.length > 0 && (
          <Button variant="primary" onClick={() => setCreating(true)}>
            {t("groups.create")}
          </Button>
        )}
      </PageHeader>
      <p className="text-sm text-muted">{t("groups.intro")}</p>
      {manage && options.data && options.data.ous.length === 0 && <p className="text-xs text-muted">{t("groups.notConfigured")}</p>}
      <div className="grid gap-4 lg:grid-cols-[minmax(0,2fr)_minmax(0,3fr)]">
        <div className="space-y-2">
          <Input type="search" value={q} onChange={(e) => setQ(e.target.value)} placeholder={t("groups.search")} aria-label={t("groups.search")} />
          {reload.error && <ErrorBox error={reload.error} />}
          {list.error && <ErrorBox error={list.error} onRetry={() => void list.refetch()} />}
          {list.isPending && <Spinner />}
          {list.data && list.data.length === 0 && <Empty>{t("groups.empty")}</Empty>}
          {list.data && list.data.length > 0 && (
            <Card>
              <ul className="divide-y divide-line text-sm">
                {list.data.map((g) => (
                  <li key={g.id}>
                    <button type="button" className={`w-full px-3 py-2 text-left hover:bg-hover ${selected === g.dn ? "bg-hover" : ""}`} onClick={() => pick(g.dn)}>
                      <div className="flex items-center gap-2">
                        <span className="min-w-0 flex-1 truncate font-medium">{g.cn}</span>
                        {g.member_count != null && <span className="text-xs text-muted">{t("groups.members", { n: g.member_count })}</span>}
                      </div>
                      <div className="flex flex-wrap items-center gap-1 text-xs text-muted">
                        <span className="font-mono">{g.sam}</span>
                        <span>· {dyn(t, `groups.category.${g.category}`)}</span>
                        {g.privileged && <Badge tone="bad">{t("groups.privileged")}</Badge>}
                        {!g.allowed && !g.privileged && <Badge>{t("groups.viewOnly")}</Badge>}
                      </div>
                    </button>
                  </li>
                ))}
              </ul>
            </Card>
          )}
        </div>
        <div>
          {created ? (
            <CreatedOperation key={created.id} op={created} onDone={pick} />
          ) : selected ? (
            <GroupCard key={selected} dn={selected} />
          ) : (
            <Empty>{t("groups.pick")}</Empty>
          )}
        </div>
      </div>
      {creating && options.data && (
        <CreateGroupDialog
          options={options.data}
          onClose={() => setCreating(false)}
          onCreated={(o) => {
            setCreating(false);
            setSelected(null);
            setCreated(o);
          }}
        />
      )}
    </div>
  );
}

// ------------------------------------------------------------------ Новая группа: операция до появления в AD

/** Операция создания группы: опрос, пока она в очереди или выполняется; выполнена — открыть группу. */
function CreatedOperation({ op, onDone }: { op: OperationView; onDone: (dn: string) => void }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const q = useQuery({
    queryKey: ["directory-op", op.id],
    queryFn: () => ok<OperationView>(api.GET("/api/directory/operations/{id}", { params: { path: { id: op.id } } })),
    initialData: op,
    refetchInterval: (s) => (busy(s.state.data ? [s.state.data] : undefined) ? 2000 : false),
  });
  const o = q.data;
  const dn = o.created_dn ?? o.target_dn;
  useEffect(() => {
    if (o.status !== "done") return;
    void qc.invalidateQueries({ queryKey: ["ad-groups"] });
    onDone(dn);
  }, [o.status, dn, onDone, qc]);
  return (
    <Card className="space-y-3 p-4 text-sm">
      <h2 className="text-base font-semibold">{t("groups.creating", { name: o.login })}</h2>
      <p className="text-xs text-muted">{t("groups.createdWait")}</p>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      <ul>
        <OperationRow o={o} lang={i18n.language} onRetried={() => void q.refetch()} />
      </ul>
    </Card>
  );
}

// ------------------------------------------------------------------ Карточка группы

type Dlg = { kind: "update" | "delete" | "add" } | { kind: "remove"; account: string; name: string } | null;

function GroupCard({ dn }: { dn: string }) {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const [dlg, setDlg] = useState<Dlg>(null);
  // Сервер отдаёт группу из зеркала, если она читалась из AD меньше минуты назад: опрос не нагружает DC.
  const q = useQuery({
    queryKey: ["ad-group", dn],
    queryFn: () => ok<GroupView>(api.GET("/api/directory/groups/one", { params: { query: { dn } } })),
    refetchInterval: (s) => (busy(s.state.data?.operations) ? 2000 : false),
  });
  const g = q.data;
  const refresh = () => {
    void qc.invalidateQueries({ queryKey: ["ad-group", dn] });
    void qc.invalidateQueries({ queryKey: ["ad-group-members", dn] });
    void qc.invalidateQueries({ queryKey: ["ad-groups"] });
  };
  // Операция завершилась — состав и список могли измениться.
  const isBusy = busy(g?.operations);
  const wasBusy = useRef(false);
  useEffect(() => {
    if (wasBusy.current && !isBusy) {
      void qc.invalidateQueries({ queryKey: ["ad-group-members", dn] });
      void qc.invalidateQueries({ queryKey: ["ad-groups"] });
    }
    wasBusy.current = isBusy;
  }, [isBusy, dn, qc]);
  if (q.error) return <ErrorBox error={q.error} onRetry={() => void q.refetch()} />;
  if (!g) return <Spinner />;
  const deleted = g.operations.some((o) => o.kind === "group.delete" && o.status === "done");
  return (
    <Card className="space-y-3 p-4 text-sm">
      <div className="flex flex-wrap items-center gap-2">
        <h2 className="min-w-0 flex-1 truncate text-base font-semibold">{g.cn}</h2>
        {g.privileged && <Badge tone="bad">{t("groups.privileged")}</Badge>}
        {!g.allowed && !g.privileged && <Badge>{t("groups.viewOnly")}</Badge>}
        {deleted && <Badge tone="bad">{t("groups.deleted")}</Badge>}
      </div>
      <div className="flex items-center gap-2">
        <span className="min-w-0 flex-1 truncate font-mono text-xs text-muted" title={g.dn}>
          {g.dn}
        </span>
        <CopyButton value={g.dn} label={t("common.copy")} />
      </div>
      <dl className="grid gap-x-4 gap-y-1 text-xs sm:grid-cols-2">
        <Row label={t("groups.sam")} value={<span className="font-mono">{g.sam}</span>} />
        <Row label={t("groups.type")} value={`${dyn(t, `groups.category.${g.category}`)} · ${dyn(t, `groups.scope.${g.scope}`)}`} />
        <Row label={t("groups.description")} value={g.description || "—"} />
        <Row label={t("groups.owner")} value={g.managed_by_name ?? (g.managed_by || "—")} />
        {g.sid && <Row label="SID" value={<span className="font-mono">{g.sid}</span>} />}
      </dl>
      {g.privileged && <p className="text-xs text-muted">{t("groups.privilegedHint")}</p>}
      {!g.allowed && !g.privileged && <p className="text-xs text-muted">{t("groups.viewOnlyHint")}</p>}
      {!deleted && (
        <div className="flex flex-wrap gap-2">
          {g.can_add_member && <Button onClick={() => setDlg({ kind: "add" })}>{t("groups.addMember")}</Button>}
          {g.can_manage && <Button onClick={() => setDlg({ kind: "update" })}>{t("groups.edit")}</Button>}
          {g.can_manage && (
            <Button variant="danger" onClick={() => setDlg({ kind: "delete" })}>
              {t("groups.delete")}
            </Button>
          )}
        </div>
      )}
      {g.operations.length > 0 && (
        <div className="border-t border-line pt-2">
          <div className="mb-1 font-medium">{t("directory.operations")}</div>
          <ul className="space-y-2">
            {g.operations.map((o) => (
              <OperationRow key={o.id} o={o} lang={i18n.language} onRetried={refresh} />
            ))}
          </ul>
        </div>
      )}
      {!deleted && g.allowed && g.members_too_many && <p className="border-t border-line pt-2 text-xs text-muted">{t("groups.membersTooMany")}</p>}
      {!deleted && g.allowed && !g.members_too_many && <Members g={g} onRemove={(account, name) => setDlg({ kind: "remove", account, name })} />}
      {dlg?.kind === "update" && <UpdateDialog g={g} onClose={() => setDlg(null)} onDone={refresh} />}
      {dlg?.kind === "delete" && <DeleteDialog g={g} onClose={() => setDlg(null)} onDone={refresh} />}
      {dlg?.kind === "add" && <MemberDialog g={g} onClose={() => setDlg(null)} onDone={refresh} />}
      {dlg?.kind === "remove" && <MemberDialog g={g} remove={{ account: dlg.account, name: dlg.name }} onClose={() => setDlg(null)} onDone={refresh} />}
    </Card>
  );
}

function Row({ label, value }: { label: string; value: React.ReactNode }) {
  return (
    <div className="min-w-0">
      <dt className="text-muted">{label}</dt>
      <dd className="break-words">{value}</dd>
    </div>
  );
}

function OperationRow({ o, lang, onRetried }: { o: OperationView; lang: string; onRetried: () => void }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const retry = useRetry(o.id);
  return (
    <li>
      <div className="flex items-center gap-2">
        <span className="min-w-0 flex-1 truncate">
          <span className="text-xs text-muted">{t("revert.number", { n: o.number })}</span> {dyn(t, `directory.kind.${KIND_KEY[o.kind] ?? "unknown"}`)} · <span className="font-mono text-xs">{o.login}</span>
        </span>
        <Badge tone={opTone[o.status] ?? "muted"}>{dyn(t, `directory.status.${o.status}`)}</Badge>
      </div>
      {o.approval && o.approval !== "pending" && (
        <div className="text-xs text-muted">
          {dyn(t, `directory.approval.${o.approval}`)}: {o.decided_by_name ?? ""}
          {o.decision_comment && ` · ${o.decision_comment}`}
        </div>
      )}
      <div className="text-xs text-muted">
        {o.requested_by_name ?? ""} {formatDate(o.created_at, lang)} · {o.basis}
        {o.changed === false && ` · ${t("directory.unchanged")}`}
      </div>
      <RevertInfo o={o} />
      {o.error && <div className="text-xs text-bad">{o.error}</div>}
      <RevertButton o={o} onDone={onRetried} />
      {o.kind === "group.create" && o.status === "failed" && !o.reverted_by && o.approval !== "rejected" && ((o.requested_by === me?.user_id && can(me, "directory.group.manage")) || can(me, "directory.manage")) && (
        <>
          <Button className="mt-1" onClick={() => retry.mutate(undefined, { onSettled: onRetried })} disabled={retry.isPending}>
            {t("directory.retry")}
          </Button>
          {retry.error && <ErrorBox error={retry.error} />}
        </>
      )}
    </li>
  );
}

function Members({ g, onRemove }: { g: GroupView; onRemove: (account: string, name: string) => void }) {
  const { t } = useTranslation();
  const [q, setQ] = useState("");
  const [offset, setOffset] = useState(0);
  const members = useQuery({
    queryKey: ["ad-group-members", g.dn, q.trim(), offset],
    queryFn: () => ok<MembersPage>(api.GET("/api/directory/groups/members", { params: { query: { dn: g.dn, q: q.trim() || null, offset, limit: PAGE } } })),
  });
  const page = members.data;
  return (
    <div className="border-t border-line pt-2">
      <div className="mb-1 flex items-center gap-2">
        <span className="font-medium">{t("groups.membersTitle")}</span>
        {page && <span className="text-xs text-muted">{page.total}</span>}
      </div>
      <Input
        type="search"
        value={q}
        onChange={(e) => {
          setQ(e.target.value);
          setOffset(0);
        }}
        placeholder={t("groups.searchMembers")}
        aria-label={t("groups.searchMembers")}
      />
      {members.error && <ErrorBox error={members.error} />}
      {members.isPending && <Spinner rows={3} />}
      {page && page.items.length === 0 && <div className="mt-2 text-xs text-muted">{t("groups.noMembers")}</div>}
      {page && page.items.length > 0 && (
        <ul className="mt-2 divide-y divide-line">
          {page.items.map((m) => (
            <li key={m.dn} className="flex flex-wrap items-center gap-2 py-1.5">
              <span className="min-w-0 flex-1">
                <span className="block truncate">{m.name}</span>
                <span className="block truncate text-xs text-muted">
                  {m.login ? <span className="font-mono">{m.login}</span> : <span className="font-mono">{m.dn}</span>}
                  {m.kind !== "user" && ` · ${dyn(t, `groups.memberKind.${m.kind}`)}`}
                  {m.enabled === false && ` · ${t("directory.disabled")}`}
                </span>
              </span>
              {g.can_remove_member && m.in_zone && m.account_id && (
                <Button variant="ghost" onClick={() => onRemove(m.account_id ?? "", m.name)}>
                  {t("groups.removeMember")}
                </Button>
              )}
            </li>
          ))}
        </ul>
      )}
      {page && page.total > PAGE && (
        <div className="mt-2 flex items-center gap-2 text-xs">
          <Button variant="ghost" disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
            {t("groups.prev")}
          </Button>
          <span className="text-muted">
            {offset + 1}–{Math.min(offset + PAGE, page.total)} / {page.total}
          </span>
          <Button variant="ghost" disabled={offset + PAGE >= page.total} onClick={() => setOffset(offset + PAGE)}>
            {t("groups.next")}
          </Button>
        </div>
      )}
    </div>
  );
}

// ------------------------------------------------------------------ Поля новой группы и выбор владельца

/** Учётка или группа из каталога — владелец группы (`managedBy`). */
export function PrincipalPicker({ value, onPick }: { value: string; onPick: (dn: string) => void }) {
  const { t } = useTranslation();
  const [q, setQ] = useState("");
  const found = useQuery({
    queryKey: ["principals", q.trim()],
    queryFn: () => ok<Principal[]>(api.GET("/api/directory/principals", { params: { query: { q: q.trim() } } })),
    enabled: q.trim().length > 1,
  });
  if (value)
    return (
      <div className="flex items-center gap-2 rounded-lg border border-line px-3 py-2 text-sm">
        <span className="min-w-0 flex-1 truncate font-mono text-xs" title={value}>
          {value}
        </span>
        <Button type="button" variant="ghost" onClick={() => onPick("")}>
          {t("common.change")}
        </Button>
      </div>
    );
  return (
    <div>
      <Input value={q} onChange={(e) => setQ(e.target.value)} placeholder={t("groups.ownerSearch")} />
      {found.data && found.data.length > 0 && (
        <ul className="mt-1 divide-y divide-line rounded-lg border border-line">
          {found.data.map((p) => (
            <li key={p.dn}>
              <button type="button" className="w-full px-3 py-2 text-left text-sm hover:bg-hover" onClick={() => onPick(p.dn)}>
                <span className="font-medium">{p.name}</span> <span className="text-xs text-muted">{dyn(t, `groups.memberKind.${p.kind}`)}</span>
                <span className="block truncate font-mono text-xs text-muted">{p.dn}</span>
              </button>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/** Поля новой группы: OU из «OU для групп», имя, sAMAccountName, тип и область, описание, владелец. */
export function NewGroupFields({ v, ous, onChange }: { v: NewGroupInput; ous: string[]; onChange: (v: NewGroupInput) => void }) {
  const { t } = useTranslation();
  const set = <K extends keyof NewGroupInput>(k: K, x: NewGroupInput[K]) => onChange({ ...v, [k]: x });
  return (
    <div className="grid gap-3">
      <Field label="OU">
        <Select value={v.ou} onChange={(e) => set("ou", e.target.value)}>
          <option value="">{t("helpdesk.choose")}</option>
          {ous.map((ou) => (
            <option key={ou} value={ou}>
              {ou}
            </option>
          ))}
        </Select>
      </Field>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={t("groups.name")} hint={t("groups.nameHint")}>
          <Input value={v.name} maxLength={64} onChange={(e) => set("name", e.target.value)} />
        </Field>
        <Field label={t("groups.sam")} hint={t("groups.samHint")}>
          <Input value={v.sam ?? ""} maxLength={256} onChange={(e) => set("sam", e.target.value)} placeholder={v.name} className="font-mono" />
        </Field>
        {samNeeded(v) && <p className="text-xs text-bad sm:col-span-2">{t("groups.samFromNameBad")}</p>}
      </div>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={t("groups.categoryLabel")}>
          <Select value={v.category ?? "security"} onChange={(e) => set("category", e.target.value as NewGroupInput["category"])}>
            <option value="security">{t("groups.category.security")}</option>
            <option value="distribution">{t("groups.category.distribution")}</option>
          </Select>
        </Field>
        <Field label={t("groups.scopeLabel")}>
          <Select value={v.scope ?? "global"} onChange={(e) => set("scope", e.target.value as NewGroupInput["scope"])}>
            <option value="global">{t("groups.scope.global")}</option>
            <option value="domain_local">{t("groups.scope.domain_local")}</option>
          </Select>
        </Field>
      </div>
      <Field label={t("groups.description")}>
        <Input value={v.description ?? ""} maxLength={1024} onChange={(e) => set("description", e.target.value)} />
      </Field>
      <Field label={t("groups.owner")} hint={t("groups.ownerHint")}>
        <PrincipalPicker value={v.managed_by ?? ""} onPick={(dn) => set("managed_by", dn)} />
      </Field>
    </div>
  );
}

// ------------------------------------------------------------------ Диалоги операций

/** Основание, заявка (если в настройках каталога она обязательна) и «Подтверждаю» — общее для операций с группой. */
function useConfirm() {
  const [basis, setBasis] = useState("");
  const [ticket, setTicket] = useState("");
  const [sure, setSure] = useState(false);
  const n = Number(ticket.trim());
  const ticketNumber = ticket.trim() && Number.isInteger(n) && n > 0 ? n : null;
  return { basis, setBasis, ticket, setTicket, sure, setSure, ticketNumber, ready: sure && !!basis.trim() && (!ticket.trim() || ticketNumber !== null) };
}

function Confirm({ c }: { c: ReturnType<typeof useConfirm> }) {
  const { t } = useTranslation();
  return (
    <>
      <Field label={t("directory.basis")}>
        <Input value={c.basis} maxLength={2000} onChange={(e) => c.setBasis(e.target.value)} />
      </Field>
      <Field label={t("groups.ticket")} hint={t("groups.ticketHint")}>
        <Input inputMode="numeric" value={c.ticket} onChange={(e) => c.setTicket(e.target.value)} placeholder="1234" />
      </Field>
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={c.sure} onChange={(e) => c.setSure(e.target.checked)} />
        {t("directory.sure")}
      </label>
    </>
  );
}

function Actions({ onClose, disabled, onConfirm, danger }: { onClose: () => void; disabled: boolean; onConfirm: () => void; danger?: boolean }) {
  const { t } = useTranslation();
  return (
    <div className="flex justify-end gap-2">
      <Button onClick={onClose}>{t("common.cancel")}</Button>
      <Button variant={danger ? "danger" : "primary"} disabled={disabled} onClick={onConfirm}>
        {t("directory.confirm")}
      </Button>
    </div>
  );
}

function CreateGroupDialog({ options, onClose, onCreated }: { options: GroupOptions; onClose: () => void; onCreated: (o: OperationView) => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [v, setV] = useState<NewGroupInput>({ ...emptyGroup, ou: options.ous.length === 1 ? (options.ous[0] ?? "") : "" });
  const c = useConfirm();
  const [key] = useState(newKey);
  const create = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/groups", {
          body: { group: { ...v, name: v.name.trim(), sam: v.sam?.trim() ?? "" }, basis: c.basis.trim(), ticket_number: c.ticketNumber, idempotency_key: key, confirm: true },
        }),
      ),
    onSuccess: (o) => {
      void qc.invalidateQueries({ queryKey: ["ad-groups"] });
      void qc.invalidateQueries({ queryKey: ["directory-approvals"] });
      onCreated(o);
    },
  });
  return (
    <Dialog open onClose={onClose} title={t("groups.create")} wide>
      <div className="space-y-3 text-sm">
        <NewGroupFields v={v} ous={options.ous} onChange={setV} />
        {options.requires_approval && <p className="text-xs text-muted">{t("groups.createApprovalHint")}</p>}
        {options.requires_approval && options.approver_missing && <p className="text-xs text-bad">{t("groups.noApprover")}</p>}
        <Confirm c={c} />
        {create.error && <ErrorBox error={create.error} />}
        <Actions onClose={onClose} disabled={!c.ready || !v.ou || !v.name.trim() || samNeeded(v) || create.isPending} onConfirm={() => create.mutate()} />
      </div>
    </Dialog>
  );
}

function UpdateDialog({ g, onClose, onDone }: { g: GroupView; onClose: () => void; onDone: () => void }) {
  const { t } = useTranslation();
  const [description, setDescription] = useState(g.description);
  const [owner, setOwner] = useState(g.managed_by);
  const c = useConfirm();
  const [key] = useState(newKey);
  const descChanged = description.trim() !== g.description.trim();
  const ownerChanged = owner !== g.managed_by;
  const save = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/groups/update", {
          body: {
            dn: g.dn,
            description: descChanged ? description.trim() : null,
            managed_by: ownerChanged ? owner : null,
            basis: c.basis.trim(),
            ticket_number: c.ticketNumber,
            idempotency_key: key,
            confirm: true,
          },
        }),
      ),
    onSuccess: () => {
      onDone();
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={t("groups.edit")}>
      <div className="space-y-3 text-sm">
        <p>{t("directory.confirmText", { action: t("groups.edit"), login: g.sam })}</p>
        <Field label={t("groups.description")}>
          <Input value={description} maxLength={1024} onChange={(e) => setDescription(e.target.value)} />
        </Field>
        <Field label={t("groups.owner")} hint={t("groups.ownerHint")}>
          <PrincipalPicker value={owner} onPick={setOwner} />
        </Field>
        <Confirm c={c} />
        {save.error && <ErrorBox error={save.error} />}
        <Actions onClose={onClose} disabled={!c.ready || (!descChanged && !ownerChanged) || save.isPending} onConfirm={() => save.mutate()} />
      </div>
    </Dialog>
  );
}

function DeleteDialog({ g, onClose, onDone }: { g: GroupView; onClose: () => void; onDone: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const c = useConfirm();
  const [key] = useState(newKey);
  const del = useMutation({
    mutationFn: () => ok<OperationView>(api.POST("/api/directory/groups/delete", { body: { dn: g.dn, basis: c.basis.trim(), ticket_number: c.ticketNumber, idempotency_key: key, confirm: true } })),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["directory-approvals"] });
      onDone();
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={t("groups.delete")}>
      <div className="space-y-3 text-sm">
        <p>{t("groups.deleteText", { name: g.cn })}</p>
        <p className="text-xs text-muted">{t("groups.deleteHint")}</p>
        <Confirm c={c} />
        {del.error && <ErrorBox error={del.error} />}
        <Actions danger onClose={onClose} disabled={!c.ready || del.isPending} onConfirm={() => del.mutate()} />
      </div>
    </Dialog>
  );
}

/** Добавить сотрудника в группу или убрать учётку из неё. */
function MemberDialog({ g, remove, onClose, onDone }: { g: GroupView; remove?: { account: string; name: string }; onClose: () => void; onDone: () => void }) {
  const { t } = useTranslation();
  const [person, setPerson] = useState<Person | null>(null);
  const c = useConfirm();
  const [key] = useState(newKey);
  const run = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/operations", {
          body: {
            kind: remove ? "group.remove_member" : "group.add_member",
            person_id: remove ? null : (person?.id ?? null),
            account_id: remove ? remove.account : null,
            group_dn: g.dn,
            basis: c.basis.trim(),
            ticket_number: c.ticketNumber,
            idempotency_key: key,
            confirm: true,
          },
        }),
      ),
    onSuccess: () => {
      onDone();
      onClose();
    },
  });
  const title = remove ? t("groups.removeMember") : t("groups.addMember");
  return (
    <Dialog open onClose={onClose} title={title}>
      <div className="space-y-3 text-sm">
        {remove ? (
          <p>{t("groups.removeText", { name: remove.name, group: g.cn })}</p>
        ) : (
          <Field label={t("groups.person")}>
            <PersonPicker value={person} onPick={setPerson} />
          </Field>
        )}
        <Confirm c={c} />
        {run.error && <ErrorBox error={run.error} />}
        <Actions onClose={onClose} disabled={!c.ready || (!remove && !person) || run.isPending} onConfirm={() => run.mutate()} />
      </div>
    </Dialog>
  );
}
