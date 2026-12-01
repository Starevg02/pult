// Админка: запись в AD (учётка записи, разрешённые OU, группы и атрибуты), создание учёток и профили учётки.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type AccountProfile, type AccountProfileInput, type DictItem, type DirectoryConfig } from "../../api/client";
import { Badge, Button, Card, Dialog, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { dyn } from "../helpdesk/helpdeskUtil";

const lines = (s: string) =>
  s
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean);

export function DirectoryAdminPage() {
  const q = useQuery({ queryKey: ["directory-config"], queryFn: () => ok<DirectoryConfig>(api.GET("/api/admin/directory")) });
  if (q.error) return <ErrorBox error={q.error} onRetry={() => void q.refetch()} />;
  if (q.isPending) return <Spinner />;
  return (
    <>
      <DirectoryForm data={q.data} />
      <Profiles data={q.data} />
    </>
  );
}

function DirectoryForm({ data }: { data: DirectoryConfig }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [writer, setWriter] = useState(data.writer_bind_dn ?? "");
  const [password, setPassword] = useState("");
  const [ous, setOus] = useState(data.user_ous.join("\n"));
  const [groups, setGroups] = useState(data.groups.join("\n"));
  const [requireTicket, setRequireTicket] = useState(data.require_ticket);
  const [attrs, setAttrs] = useState<string[]>(data.attributes);
  const [createOus, setCreateOus] = useState(data.create_ous.join("\n"));
  const [suffixes, setSuffixes] = useState(data.upn_suffixes.join("\n"));
  const [template, setTemplate] = useState(data.login_template);
  const [approval, setApproval] = useState(data.create_requires_approval);
  const [groupOus, setGroupOus] = useState(data.group_ous.join("\n"));
  const [groupApproval, setGroupApproval] = useState(data.group_create_requires_approval);
  const [archive, setArchive] = useState(data.archive_ou);
  const toggle = (a: string, on: boolean) => setAttrs((cur) => (on ? [...cur.filter((x) => x !== a), a] : cur.filter((x) => x !== a)));
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: () =>
      ok<DirectoryConfig>(
        api.PUT("/api/admin/directory", {
          body: {
            writer_bind_dn: writer.trim() || null,
            writer_password: password || null,
            user_ous: lines(ous),
            groups: lines(groups),
            require_ticket: requireTicket,
            attributes: data.editable_attributes.filter((a) => attrs.includes(a)),
            create_ous: lines(createOus),
            upn_suffixes: lines(suffixes),
            login_template: template.trim(),
            create_requires_approval: approval,
            group_ous: lines(groupOus),
            group_create_requires_approval: groupApproval,
            archive_ou: archive.trim(),
          },
        }),
      ),
    onSuccess: () => {
      setPassword("");
      void qc.invalidateQueries({ queryKey: ["directory-config"] });
    },
  });
  return (
    <div className="mx-auto max-w-3xl space-y-4">
      <PageHeader title={t("admin.directory.title")}>
        {data.ldaps ? <Badge tone="ok">LDAPS</Badge> : <Badge tone="bad">{t("admin.directory.noLdaps")}</Badge>}
      </PageHeader>
      <p className="text-sm text-muted">{t("admin.directory.intro")}</p>
      <Card className="grid gap-4 p-5">
        <Field label={t("admin.directory.writer")} hint={t("admin.directory.writerHint")}>
          <Input value={writer} onChange={(e) => setWriter(e.target.value)} placeholder="CN=svc-pult-write,OU=Service,DC=…" />
        </Field>
        <Field label={t("admin.directory.writerPassword")} hint={data.has_writer_password ? t("admin.ad.passwordKept") : undefined}>
          <Input type="password" autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} />
        </Field>
        <Field label={t("admin.directory.ous")} hint={t("admin.directory.ousHint")}>
          <textarea
            rows={4}
            value={ous}
            onChange={(e) => setOus(e.target.value)}
            className="w-full rounded-lg border border-control bg-paper px-3 py-2 font-mono text-xs focus:border-accent"
            placeholder="OU=Users,DC=…"
          />
        </Field>
        <Field label={t("admin.directory.groups")} hint={t("admin.directory.groupsHint")}>
          <textarea
            rows={4}
            value={groups}
            onChange={(e) => setGroups(e.target.value)}
            className="w-full rounded-lg border border-control bg-paper px-3 py-2 font-mono text-xs focus:border-accent"
            placeholder="CN=…,OU=Groups,DC=…"
          />
        </Field>
        <Field label={t("admin.directory.attributes")} hint={t("admin.directory.attributesHint")}>
          <div className="grid gap-1 sm:grid-cols-2">
            {data.editable_attributes.map((a) => (
              <label key={a} className="flex items-center gap-2 text-sm">
                <input type="checkbox" checked={attrs.includes(a)} onChange={(e) => toggle(a, e.target.checked)} />
                {dyn(t, `directory.attr.${a}`)} <span className="font-mono text-xs text-muted">{a}</span>
              </label>
            ))}
          </div>
        </Field>
        <label className="flex items-center gap-2 text-sm">
          <input type="checkbox" checked={requireTicket} onChange={(e) => setRequireTicket(e.target.checked)} />
          {t("admin.directory.requireTicket")}
        </label>
        <h2 className="border-t border-line pt-4 text-sm font-semibold">{t("admin.directory.creation")}</h2>
        <Field label={t("admin.directory.createOus")} hint={t("admin.directory.createOusHint")}>
          <textarea
            rows={3}
            value={createOus}
            onChange={(e) => setCreateOus(e.target.value)}
            className="w-full rounded-lg border border-control bg-paper px-3 py-2 font-mono text-xs focus:border-accent"
            placeholder="OU=New,OU=Staff,DC=…"
          />
        </Field>
        <Field label={t("admin.directory.upnSuffixes")} hint={t("admin.directory.upnSuffixesHint", { def: data.default_upn_suffix || "—" })}>
          <textarea
            rows={2}
            value={suffixes}
            onChange={(e) => setSuffixes(e.target.value)}
            className="w-full rounded-lg border border-control bg-paper px-3 py-2 font-mono text-xs focus:border-accent"
            placeholder={data.default_upn_suffix || "example.com"}
          />
        </Field>
        <Field label={t("admin.directory.loginTemplate")} hint={t("admin.directory.loginTemplateHint")}>
          <Input value={template} onChange={(e) => setTemplate(e.target.value)} placeholder="{f}.{last}" className="font-mono" />
        </Field>
        <label className="flex items-center gap-2 text-sm">
          <input type="checkbox" checked={approval} onChange={(e) => setApproval(e.target.checked)} />
          {t("admin.directory.requireApproval")}
        </label>
        {!approval && <p className="text-xs text-bad">{t("admin.directory.noApprovalWarn")}</p>}
        <h2 className="border-t border-line pt-4 text-sm font-semibold">{t("admin.directory.groupSection")}</h2>
        <Field label={t("admin.directory.groupOus")} hint={t("admin.directory.groupOusHint")}>
          <textarea
            rows={3}
            value={groupOus}
            onChange={(e) => setGroupOus(e.target.value)}
            className="w-full rounded-lg border border-control bg-paper px-3 py-2 font-mono text-xs focus:border-accent"
            placeholder="OU=Groups,OU=Pult,DC=…"
          />
        </Field>
        <label className="flex items-center gap-2 text-sm">
          <input type="checkbox" checked={groupApproval} onChange={(e) => setGroupApproval(e.target.checked)} />
          {t("admin.directory.groupApproval")}
        </label>
        <p className="text-xs text-muted">{t("admin.directory.groupDeleteHint")}</p>
        <h2 className="border-t border-line pt-4 text-sm font-semibold">{t("admin.directory.offboardSection")}</h2>
        <Field label={t("admin.directory.archiveOu")} hint={t("admin.directory.archiveOuHint")}>
          <Input className="font-mono text-xs" value={archive} onChange={(e) => setArchive(e.target.value)} placeholder="OU=Fired,DC=…" />
        </Field>
        <p className="text-xs text-muted">{t("admin.directory.noDeleteHint")}</p>
        <div>
          {save.error && <ErrorBox error={save.error} />}
          <Button variant="primary" onClick={() => save.mutate()} disabled={save.isPending}>
            {t("common.save")}
          </Button>
        </div>
      </Card>
    </div>
  );
}

// ------------------------------------------------------------------ Профили учётки

const emptyProfile: AccountProfileInput = { name: "", department_id: null, position_id: null, ou: "", groups: [], attributes: {}, upn_suffix: "", is_active: true, sort: 0 };

/** Профили учётки: подразделение / должность → OU, группы, атрибуты, суффикс UPN. Подставляются в форму создания. */
function Profiles({ data }: { data: DirectoryConfig }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const q = useQuery({ queryKey: ["directory-profiles"], queryFn: () => ok<AccountProfile[]>(api.GET("/api/admin/directory/profiles")) });
  const [edit, setEdit] = useState<{ id: string | null; v: AccountProfileInput } | null>(null);
  const remove = useMutation({
    mutationFn: (id: string) => ok(api.DELETE("/api/admin/directory/profiles/{id}", { params: { path: { id } } })),
    onSettled: () => void qc.invalidateQueries({ queryKey: ["directory-profiles"] }),
  });
  if (data.create_ous.length === 0) return null;
  return (
    <div className="mx-auto mt-4 max-w-3xl space-y-2">
      <div className="flex items-center gap-2">
        <h2 className="text-base font-semibold">{t("admin.directory.profiles")}</h2>
        <Button className="ml-auto" onClick={() => setEdit({ id: null, v: emptyProfile })}>
          + {t("common.add")}
        </Button>
      </div>
      <p className="text-sm text-muted">{t("admin.directory.profilesHint")}</p>
      {q.error && <ErrorBox error={q.error} />}
      {remove.error && <ErrorBox error={remove.error} />}
      {q.data && q.data.length > 0 && (
        <Card>
          <ul className="divide-y divide-line text-sm">
            {q.data.map((p) => (
              <li key={p.id} className="flex flex-wrap items-center gap-2 px-3 py-2">
                <span className="min-w-0 flex-1">
                  <span className="font-medium">{p.name}</span>
                  {!p.is_active && <span className="text-xs text-muted"> · {t("admin.directory.inactive")}</span>}
                  <span className="block truncate text-xs text-muted">{[p.department_name, p.position_name, p.ou].filter(Boolean).join(" · ")}</span>
                </span>
                <Button
                  variant="ghost"
                  onClick={() =>
                    setEdit({
                      id: p.id,
                      v: { name: p.name, department_id: p.department_id, position_id: p.position_id, ou: p.ou, groups: p.groups, attributes: p.attributes, upn_suffix: p.upn_suffix, is_active: p.is_active, sort: p.sort },
                    })
                  }
                >
                  {t("common.edit")}
                </Button>
                <Button variant="ghost" onClick={() => remove.mutate(p.id)} disabled={remove.isPending}>
                  {t("common.remove")}
                </Button>
              </li>
            ))}
          </ul>
        </Card>
      )}
      {edit && <ProfileDialog data={data} id={edit.id} initial={edit.v} onClose={() => setEdit(null)} />}
    </div>
  );
}

function ProfileDialog({ data, id, initial, onClose }: { data: DirectoryConfig; id: string | null; initial: AccountProfileInput; onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [v, setV] = useState<AccountProfileInput>(initial);
  const departments = useQuery({ queryKey: ["departments"], queryFn: () => ok<DictItem[]>(api.GET("/api/phonebook/departments", { params: { query: {} } })) });
  const positions = useQuery({ queryKey: ["positions"], queryFn: () => ok<DictItem[]>(api.GET("/api/phonebook/positions", { params: { query: {} } })) });
  const suffixes = data.upn_suffixes.length > 0 ? data.upn_suffixes : [data.default_upn_suffix].filter(Boolean);
  const attrs = data.attributes.filter((a) => !["givenName", "sn", "displayName"].includes(a));
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: () =>
      id
        ? ok(api.PUT("/api/admin/directory/profiles/{id}", { params: { path: { id } }, body: v }))
        : ok(api.POST("/api/admin/directory/profiles", { body: v })),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["directory-profiles"] });
      onClose();
    },
  });
  const set = <K extends keyof AccountProfileInput>(k: K, x: AccountProfileInput[K]) => setV((s) => ({ ...s, [k]: x }));
  return (
    <Dialog open onClose={onClose} title={t("admin.directory.profile")} wide>
      <div className="grid gap-3 text-sm">
        <Field label={t("admin.directory.profileName")}>
          <Input value={v.name} maxLength={200} onChange={(e) => set("name", e.target.value)} />
        </Field>
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={t("person.department")}>
            <Select value={v.department_id ?? ""} onChange={(e) => set("department_id", e.target.value || null)}>
              <option value="">—</option>
              {departments.data?.map((d) => (
                <option key={d.id} value={d.id}>
                  {d.name}
                </option>
              ))}
            </Select>
          </Field>
          <Field label={t("person.position")}>
            <Select value={v.position_id ?? ""} onChange={(e) => set("position_id", e.target.value || null)}>
              <option value="">—</option>
              {positions.data?.map((d) => (
                <option key={d.id} value={d.id}>
                  {d.name}
                </option>
              ))}
            </Select>
          </Field>
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label="OU">
            <Select value={v.ou ?? ""} onChange={(e) => set("ou", e.target.value)}>
              <option value="">—</option>
              {[...new Set([...data.create_ous, v.ou ?? ""].filter(Boolean))].map((ou) => (
                <option key={ou} value={ou}>
                  {ou}
                </option>
              ))}
            </Select>
          </Field>
          <Field label={t("createAccount.upnSuffix")}>
            <Select value={v.upn_suffix ?? ""} onChange={(e) => set("upn_suffix", e.target.value)}>
              <option value="">—</option>
              {suffixes.map((s) => (
                <option key={s} value={s}>
                  @{s}
                </option>
              ))}
            </Select>
          </Field>
        </div>
        {data.groups.length > 0 && (
          <Field label={t("createAccount.groups")} group>
            <div className="grid gap-1 sm:grid-cols-2">
              {data.groups.map((g) => (
                <label key={g} className="flex items-center gap-2" title={g}>
                  <input
                    type="checkbox"
                    checked={v.groups?.includes(g) ?? false}
                    onChange={(e) => set("groups", e.target.checked ? [...(v.groups ?? []), g] : (v.groups ?? []).filter((x) => x !== g))}
                  />
                  <span className="truncate font-mono text-xs">{g}</span>
                </label>
              ))}
            </div>
          </Field>
        )}
        {attrs.length > 0 && (
          <div className="grid gap-3 sm:grid-cols-2">
            {attrs.map((a) => (
              <Field key={a} label={dyn(t, `directory.attr.${a}`)}>
                <Input value={v.attributes?.[a] ?? ""} onChange={(e) => set("attributes", { ...v.attributes, [a]: e.target.value })} />
              </Field>
            ))}
          </div>
        )}
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={v.is_active ?? true} onChange={(e) => set("is_active", e.target.checked)} />
          {t("admin.directory.active")}
        </label>
        {save.error && <ErrorBox error={save.error} />}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button variant="primary" disabled={!v.name.trim() || save.isPending} onClick={() => save.mutate()}>
            {t("common.save")}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}
