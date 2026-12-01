// «Создать учётку AD»: форма с профилем, предпросмотр (DN, логин, UPN, группы), подтверждение, ход операции
// и временный пароль — один раз. Запись в AD делает сервер фоновой задачей (по умолчанию после согласования).
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type AccountProfile, type CreateOptions, type CreatePreview, type NewUserInput, type OperationView } from "../../api/client";
import { Badge, Button, CopyButton, Dialog, ErrorBox, Field, Input, Select, Spinner } from "../../ui";
import { groupName, useRetry } from "./directoryUtil";
import { dyn } from "./helpdeskUtil";

const newKey = () => (globalThis.crypto?.randomUUID ? globalThis.crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`);

/** Для кого создаём: сотрудник справочника (ФИО, подразделение и должность — для выбора профиля). */
export type NewAccountFor = {
  person_id?: string | null;
  last_name?: string;
  first_name?: string;
  middle_name?: string | null;
  department_id?: string | null;
  position_id?: string | null;
};

/** Профиль по подразделению и должности: оба совпали — лучший, потом должность, потом подразделение. */
function pickProfile(profiles: AccountProfile[], who: NewAccountFor): AccountProfile | undefined {
  const score = (p: AccountProfile) => {
    if (p.department_id && p.department_id !== who.department_id) return -1;
    if (p.position_id && p.position_id !== who.position_id) return -1;
    return (p.position_id ? 2 : 0) + (p.department_id ? 1 : 0);
  };
  const best = profiles.map((p) => [score(p), p] as const).filter(([s]) => s > 0);
  best.sort((a, b) => b[0] - a[0]);
  return best[0]?.[1];
}

export function CreateAccountDialog({ who, ticket, onClose }: { who: NewAccountFor; ticket?: { number: number; item?: string }; onClose: () => void }) {
  const { t } = useTranslation();
  const q = useQuery({ queryKey: ["directory-create-options"], queryFn: () => ok<CreateOptions>(api.GET("/api/directory/create-options")) });
  return (
    <Dialog open onClose={onClose} title={t("createAccount.title")} wide>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && <CreateForm o={q.data} who={who} ticket={ticket} onClose={onClose} />}
    </Dialog>
  );
}

function CreateForm({ o, who, ticket, onClose }: { o: CreateOptions; who: NewAccountFor; ticket?: { number: number; item?: string }; onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const auto = pickProfile(o.profiles, who);
  const [profile, setProfile] = useState(auto?.id ?? "");
  const [form, setForm] = useState<NewUserInput>(() => ({
    last_name: who.last_name ?? "",
    first_name: who.first_name ?? "",
    middle_name: who.middle_name ?? "",
    ou: auto?.ou || o.ous[0] || "",
    upn_suffix: auto?.upn_suffix || o.upn_suffixes[0] || null,
    login: null,
    groups: auto?.groups ?? [],
    attributes: Object.fromEntries(o.attributes.map((a) => [a, auto?.attributes[a] ?? ""])),
    profile_id: auto?.id ?? null,
    person_id: who.person_id ?? null,
  }));
  const [basis, setBasis] = useState(ticket ? t("directory.basisDefault", { n: ticket.number }) : t("createAccount.basisDefault"));
  const [sure, setSure] = useState(false);
  const [key] = useState(newKey);
  const [checked, setChecked] = useState<string | null>(null);
  const [op, setOp] = useState<OperationView | null>(null);
  const body = (): NewUserInput => ({ ...form, login: form.login?.trim() || null, middle_name: form.middle_name?.trim() ?? "" });
  const snapshot = JSON.stringify(body());
  const preview = useMutation({
    mutationFn: () => ok<CreatePreview>(api.POST("/api/directory/users/preview", { body: body() })),
    onSuccess: () => setChecked(snapshot),
  });
  const create = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/users", {
          body: {
            user: body(),
            basis: basis.trim(),
            ticket_number: ticket?.number ?? null,
            checklist_item_id: ticket?.item ?? null,
            idempotency_key: key,
            confirm: true,
          },
        }),
      ),
    onSuccess: (v) => {
      setOp(v);
      if (ticket) void qc.invalidateQueries({ queryKey: ["directory-ops", ticket.number] });
    },
  });
  const set = <K extends keyof NewUserInput>(k: K, v: NewUserInput[K]) => setForm((f) => ({ ...f, [k]: v }));
  const applyProfile = (id: string) => {
    setProfile(id);
    const p = o.profiles.find((x) => x.id === id);
    if (!p) {
      set("profile_id", null);
      return;
    }
    setForm((f) => ({
      ...f,
      profile_id: p.id,
      ou: p.ou || f.ou,
      upn_suffix: p.upn_suffix || f.upn_suffix,
      groups: p.groups,
      attributes: Object.fromEntries(o.attributes.map((a) => [a, p.attributes[a] ?? f.attributes?.[a] ?? ""])),
    }));
  };

  if (op) return <Progress initial={op} number={ticket?.number} onClose={onClose} />;
  const blocked = o.ous.length === 0 ? t("createAccount.noScope") : !o.writer ? t("createAccount.noWriter") : !o.ldaps ? t("createAccount.noLdaps") : null;
  if (blocked)
    return (
      <div className="space-y-3 text-sm">
        <p className="text-bad">{blocked}</p>
        <div className="flex justify-end">
          <Button onClick={onClose}>{t("common.close")}</Button>
        </div>
      </div>
    );
  const pv = preview.data;
  const fresh = !!pv && checked === snapshot;
  const noApprover = o.approver_missing || !!pv?.approver_missing;
  return (
    <div className="space-y-3 text-sm">
      {o.profiles.length > 0 && (
        <Field label={t("createAccount.profile")}>
          <Select value={profile} onChange={(e) => applyProfile(e.target.value)}>
            <option value="">{t("createAccount.noProfile")}</option>
            {o.profiles.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </Select>
        </Field>
      )}
      <div className="grid gap-3 sm:grid-cols-3">
        <Field label={t("person.last_name")}>
          <Input value={form.last_name} maxLength={64} onChange={(e) => set("last_name", e.target.value)} />
        </Field>
        <Field label={t("person.first_name")}>
          <Input value={form.first_name} maxLength={64} onChange={(e) => set("first_name", e.target.value)} />
        </Field>
        <Field label={t("person.middle_name")}>
          <Input value={form.middle_name ?? ""} maxLength={64} onChange={(e) => set("middle_name", e.target.value)} />
        </Field>
      </div>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={t("createAccount.ou")}>
          <Select value={form.ou} onChange={(e) => set("ou", e.target.value)}>
            {[...new Set([...o.ous, form.ou].filter(Boolean))].map((ou) => (
              <option key={ou} value={ou}>
                {ou}
              </option>
            ))}
          </Select>
        </Field>
        <Field label={t("createAccount.upnSuffix")}>
          <Select value={form.upn_suffix ?? ""} onChange={(e) => set("upn_suffix", e.target.value)}>
            {o.upn_suffixes.map((s) => (
              <option key={s} value={s}>
                @{s}
              </option>
            ))}
          </Select>
        </Field>
      </div>
      <Field label={t("createAccount.login")} hint={t("createAccount.loginHint", { template: o.login_template })}>
        <Input value={form.login ?? ""} maxLength={20} onChange={(e) => set("login", e.target.value)} placeholder={pv?.login ?? ""} className="font-mono" />
      </Field>
      {o.groups.length > 0 && (
        <Field label={t("createAccount.groups")} group>
          <div className="grid gap-1 sm:grid-cols-2">
            {o.groups.map((g) => (
              <label key={g} className="flex items-center gap-2" title={g}>
                <input
                  type="checkbox"
                  checked={form.groups?.includes(g) ?? false}
                  onChange={(e) => set("groups", e.target.checked ? [...(form.groups ?? []), g] : (form.groups ?? []).filter((x) => x !== g))}
                />
                {groupName(g)}
              </label>
            ))}
          </div>
        </Field>
      )}
      {o.attributes.length > 0 && (
        <div className="grid gap-3 sm:grid-cols-2">
          {o.attributes.map((a) => (
            <Field key={a} label={dyn(t, `directory.attr.${a}`)} hint={a === "manager" ? t("directory.managerHint") : undefined}>
              <Input
                value={form.attributes?.[a] ?? ""}
                onChange={(e) => set("attributes", { ...form.attributes, [a]: e.target.value })}
                placeholder={a === "manager" ? "CN=…,OU=…,DC=…" : undefined}
              />
            </Field>
          ))}
        </div>
      )}
      <Field label={t("directory.basis")}>
        <Input value={basis} maxLength={2000} onChange={(e) => setBasis(e.target.value)} />
      </Field>
      <p className="text-xs text-muted">{t("createAccount.noMail")}</p>
      {preview.error && <ErrorBox error={preview.error} />}
      {pv && (
        <div className={`rounded-lg border border-line p-3 ${fresh ? "bg-sunken" : "opacity-60"}`}>
          <div className="mb-1 font-medium">{t("createAccount.previewTitle")}</div>
          <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 text-xs">
            <dt className="text-muted">{t("createAccount.login")}</dt>
            <dd className="font-mono">{pv.login}</dd>
            <dt className="text-muted">UPN</dt>
            <dd className="font-mono">{pv.upn}</dd>
            <dt className="text-muted">DN</dt>
            <dd className="font-mono break-all">{pv.dn}</dd>
            <dt className="text-muted">{t("createAccount.groups")}</dt>
            <dd>{pv.groups.length > 0 ? pv.groups.map(groupName).join(", ") : "—"}</dd>
          </dl>
          {pv.login_adjusted && <div className="mt-1 text-xs text-muted">{t("createAccount.adjusted")}</div>}
          {pv.requires_approval && <div className="mt-1 text-xs text-accent">{t("createAccount.needsApproval")}</div>}
          {!fresh && <div className="mt-1 text-xs text-bad">{t("createAccount.changed")}</div>}
        </div>
      )}
      {fresh && (
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={sure} onChange={(e) => setSure(e.target.checked)} />
          {t("directory.sure")}
        </label>
      )}
      {noApprover && <p className="text-xs text-bad">{t("createAccount.noApprover")}</p>}
      {create.error && <ErrorBox error={create.error} />}
      <div className="flex justify-end gap-2">
        <Button onClick={onClose}>{t("common.cancel")}</Button>
        <Button onClick={() => preview.mutate()} disabled={!form.last_name.trim() || !form.first_name.trim() || !form.ou || preview.isPending}>
          {t("createAccount.preview")}
        </Button>
        <Button variant="primary" disabled={!fresh || !sure || !basis.trim() || noApprover || create.isPending} onClick={() => create.mutate()}>
          {t("createAccount.create")}
        </Button>
      </div>
    </div>
  );
}

/** Ход операции: согласование, создание, итог; пароль — один раз. */
function Progress({ initial, number, onClose }: { initial: OperationView; number?: number; onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const q = useQuery({
    queryKey: ["directory-op", initial.id],
    queryFn: () => ok<OperationView>(api.GET("/api/directory/operations/{id}", { params: { path: { id: initial.id } } })),
    initialData: initial,
    // На согласовании — реже: решение может прийти не скоро.
    refetchInterval: (s) => {
      const st = s.state.data?.status ?? "";
      return st === "approval" ? 10000 : ["queued", "running"].includes(st) ? 2000 : false;
    },
  });
  const reveal = useMutation({
    mutationFn: () => ok<{ password: string }>(api.POST("/api/directory/operations/{id}/password", { params: { path: { id: initial.id } } })),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: ["directory-op", initial.id] });
      if (number) void qc.invalidateQueries({ queryKey: ["directory-ops", number] });
    },
  });
  const retry = useRetry(initial.id, number);
  const op = q.data;
  const close = () => {
    reveal.reset();
    if (number) void qc.invalidateQueries({ queryKey: ["ticket", number] });
    void qc.invalidateQueries({ queryKey: ["ad-account"] });
    onClose();
  };
  return (
    <div className="space-y-3 text-sm">
      <div className="flex items-center gap-2">
        <span className="font-mono">{op.login}</span>
        <Badge tone={op.status === "done" ? "ok" : op.status === "failed" ? "bad" : "accent"}>{dyn(t, `directory.status.${op.status}`)}</Badge>
      </div>
      {op.status === "approval" && <p>{t("createAccount.waiting")}</p>}
      {(op.status === "queued" || op.status === "running") && <p>{t("createAccount.running")}</p>}
      {op.status === "done" && <p className="text-ok">{t("createAccount.done", { login: op.login })}</p>}
      {op.created_dn && <div className="font-mono text-xs break-all text-muted">{op.created_dn}</div>}
      {op.status === "failed" && <p className="text-bad">{op.error}</p>}
      {op.status === "failed" && op.approval !== "rejected" && (
        <Button onClick={() => retry.mutate()} disabled={retry.isPending}>
          {t("directory.retry")}
        </Button>
      )}
      {retry.error && <ErrorBox error={retry.error} />}
      {op.status === "done" &&
        (reveal.data ? (
          <div className="space-y-1">
            <p className="text-xs text-muted">{t("directory.onceHint")}</p>
            <div className="flex items-center gap-2 rounded-lg border border-line bg-sunken px-3 py-2">
              <span className="font-mono text-base select-all">{reveal.data.password}</span>
              <CopyButton value={reveal.data.password} label={t("common.copy")} />
            </div>
          </div>
        ) : (
          op.has_password && (
            <Button variant="primary" onClick={() => reveal.mutate()} disabled={reveal.isPending}>
              {t("directory.showPassword")}
            </Button>
          )
        ))}
      {reveal.error && <ErrorBox error={reveal.error} />}
      <div className="flex justify-end">
        <Button onClick={close}>{t("common.close")}</Button>
      </div>
    </div>
  );
}
