// Админка «Запросов доступа»: ресурсы (и импорт папок из CSV), робот исполнения, принтеры из «Оборудования».
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import {
  api,
  ok,
  type Extension,
  type GroupOptions,
  type NewGroupInput,
  type PrinterTable,
  type ResourceImportResult,
  type ResourceInput,
  type ResourceView,
  type RobotSettings,
  type RobotSettingsInput,
  type RobotStatus,
} from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe, useModule } from "../../session";
import { Badge, Button, Card, CopyButton, Dialog, Empty, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { dyn, type Tone } from "../helpdesk/helpdeskUtil";
import { PersonPicker } from "../helpdesk/NewTicketPage";
import { TicketLink } from "../helpdesk/parts";
import { fullName } from "../phonebookUtil";
import { ReconciliationLink } from "../access/ReconciliationPage";
import { NewGroupFields } from "../directory/GroupsPage";
import { emptyGroup, useRetry } from "../helpdesk/directoryUtil";

const KINDS = ["ad_group", "printer", "share", "application", "external", "manual"] as const;

/** Создание новой группы ресурса: статус, отказ согласующего (ресурс можно включить вручную), «Повторить». */
function NewGroupState({ r, opId }: { r: ResourceView; opId: string }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const qc = useQueryClient();
  const retry = useRetry(opId);
  const rejected = r.group_operation_approval === "rejected";
  const canRetry = r.group_operation_status === "failed" && !rejected && (can(me, "directory.group.manage") || can(me, "directory.manage"));
  return (
    <div className="mt-1 text-xs">
      {rejected ? (
        <Badge tone="bad">{t("admin.access.newGroupRejected")}</Badge>
      ) : (
        <Badge tone={r.group_operation_status === "failed" ? "bad" : "accent"}>
          {t("admin.access.newGroupState", { status: dyn(t, `directory.status.${r.group_operation_status ?? "queued"}`) })}
        </Badge>
      )}
      {r.group_operation_error && !rejected && <span className="ml-2 text-bad">{r.group_operation_error}</span>}
      {canRetry && (
        <Button className="ml-2" variant="ghost" disabled={retry.isPending} onClick={() => retry.mutate(undefined, { onSettled: () => void qc.invalidateQueries({ queryKey: ["access-resources-admin"] }) })}>
          {t("directory.retry")}
        </Button>
      )}
      {retry.error && <ErrorBox error={retry.error} />}
    </div>
  );
}
/** Типы, у которых есть группа AD (у принтера и группы — обязательна). */
const WITH_GROUP = ["ad_group", "printer", "share", "application"];
const WITH_PATH = ["printer", "share"];

const area = "w-full rounded-lg border border-control bg-paper px-3 py-2 font-mono text-xs focus:border-accent";

type Editing = { id: string | null; input: ResourceInput; ownerName: string };

export function AccessResourcesPage() {
  const { t } = useTranslation();
  // Пока новая группа ресурса создаётся — опрос: ресурс включится сам.
  const q = useQuery({
    queryKey: ["access-resources-admin"],
    queryFn: () => ok<ResourceView[]>(api.GET("/api/admin/helpdesk/access/resources")),
    refetchInterval: (s) => (s.state.data?.some((r) => r.group_operation_status === "queued" || r.group_operation_status === "running") ? 3000 : false),
  });
  const [edit, setEdit] = useState<Editing | null>(null);
  const [importing, setImporting] = useState(false);
  const blank: Editing = { id: null, ownerName: "", input: { kind: "ad_group", name: "", description: "", group_dn: "", owner_id: "", is_active: true } };
  return (
    <div className="mx-auto max-w-4xl">
      <PageHeader title={t("admin.menu.accessResources")}>
        <ReconciliationLink />
        <Button onClick={() => setImporting(true)}>{t("admin.access.import")}</Button>
        <Button variant="primary" onClick={() => setEdit(blank)}>
          {t("common.add")}
        </Button>
      </PageHeader>
      <p className="mb-4 text-sm text-muted">{t("admin.access.intro")}</p>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && q.data.length === 0 && <Empty>{t("admin.access.empty")}</Empty>}
      {q.data && q.data.length > 0 && (
        <Card className="overflow-x-auto">
          <table className="w-full text-sm">
            <thead className="border-b border-line text-left text-xs text-muted">
              <tr>
                <th className="px-3 py-2 font-medium">{t("access.resource")}</th>
                <th className="px-3 py-2 font-medium">{t("admin.access.owner")}</th>
                <th className="px-3 py-2 font-medium" />
              </tr>
            </thead>
            <tbody>
              {q.data.map((r) => (
                <tr key={r.id} className={`border-b border-line last:border-0 ${r.is_active ? "" : "text-muted"}`}>
                  <td className="px-3 py-2">
                    <div className="font-medium">{r.name}</div>
                    <div className="text-xs text-muted">
                      {dyn(t, `access.kind.${r.kind}`)}
                      {r.group_dn && <span className="ml-2 font-mono">{r.group_dn}</span>}
                      {r.path && <span className="ml-2 font-mono">{r.path}</span>}
                      {r.program && <span className="ml-2">{r.program}</span>}
                      {r.extension_name && <span className="ml-2">{r.extension_name}</span>}
                    </div>
                    {r.warning && <div className="mt-1 text-xs text-bad">{r.warning}</div>}
                    {r.group_operation_id && r.group_operation_status !== "done" && <NewGroupState r={r} opId={r.group_operation_id} />}
                  </td>
                  <td className="px-3 py-2">{r.owner_name ?? "—"}</td>
                  <td className="px-3 py-2 text-right">
                    {!r.is_active && <Badge>{t("admin.access.inactive")}</Badge>}{" "}
                    <Button
                      variant="ghost"
                      onClick={() =>
                        setEdit({
                          id: r.id,
                          ownerName: r.owner_name ?? "",
                          input: {
                            kind: r.kind,
                            name: r.name,
                            description: r.description,
                            group_dn: r.group_dn ?? "",
                            path: r.path ?? "",
                            program: r.program ?? "",
                            extension_id: r.extension_id ?? null,
                            owner_id: r.owner_id,
                            is_active: r.is_active,
                          },
                        })
                      }
                    >
                      {t("common.edit")}
                    </Button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}
      {edit && <ResourceDialog edit={edit} onClose={() => setEdit(null)} />}
      {importing && <ImportDialog onClose={() => setImporting(false)} />}
    </div>
  );
}

function OwnerField({ id, name, onPick }: { id: string; name: string; onPick: (id: string, name: string) => void }) {
  const { t } = useTranslation();
  return (
    <Field label={t("admin.access.owner")} hint={t("admin.access.ownerHint")}>
      {id ? (
        <div className="flex items-center gap-2 rounded-lg border border-line px-3 py-2 text-sm">
          <span className="font-medium">{name || "—"}</span>
          <Button variant="ghost" className="ml-auto" onClick={() => onPick("", "")}>
            {t("common.change")}
          </Button>
        </div>
      ) : (
        <PersonPicker value={null} onPick={(p) => p && onPick(p.id, fullName(p))} />
      )}
    </Field>
  );
}

function ResourceDialog({ edit, onClose }: { edit: Editing; onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [v, setV] = useState(edit.input);
  const [ownerName, setOwnerName] = useState(edit.ownerName);
  const external = v.kind === "external";
  const extensions = useQuery({
    queryKey: ["extensions"],
    queryFn: () => ok<Extension[]>(api.GET("/api/admin/extensions")),
    enabled: external,
    retry: false,
  });
  const hooks = extensions.data?.filter((e) => e.manifest.webhook) ?? [];
  // Новая группа AD вместе с ресурсом: только при создании ресурса «Группа AD».
  const me = useMe().data;
  const groupsOn = useModule("directory") && can(me, "directory.group.manage") && !edit.id;
  const groupOptions = useQuery({
    queryKey: ["group-options"],
    queryFn: () => ok<GroupOptions>(api.GET("/api/directory/group-options")),
    enabled: groupsOn && v.kind === "ad_group",
    retry: false,
  });
  const canNewGroup = groupsOn && v.kind === "ad_group" && (groupOptions.data?.ous.length ?? 0) > 0;
  const [newGroup, setNewGroup] = useState<NewGroupInput | null>(null);
  const [ticket, setTicket] = useState("");
  const ticketNumber = Number(ticket.trim());
  const withNewGroup = canNewGroup && newGroup !== null;
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: () => {
      const g = WITH_GROUP.includes(v.kind) && !withNewGroup;
      const body: ResourceInput = {
        ...v,
        new_group: withNewGroup ? { ...newGroup, name: newGroup.name.trim(), sam: newGroup.sam?.trim() ?? "" } : null,
        ticket_number: withNewGroup && Number.isInteger(ticketNumber) && ticketNumber > 0 ? ticketNumber : null,
        group_dn: g ? v.group_dn?.trim() || null : null,
        path: WITH_PATH.includes(v.kind) ? v.path?.trim() || null : null,
        program: v.kind === "application" ? v.program?.trim() || null : null,
        extension_id: external ? v.extension_id || null : null,
      };
      return edit.id
        ? ok(api.PUT("/api/admin/helpdesk/access/resources/{id}", { params: { path: { id: edit.id } }, body }))
        : ok(api.POST("/api/admin/helpdesk/access/resources", { body }));
    },
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["access-resources-admin"] });
      void qc.invalidateQueries({ queryKey: ["access-resources"] });
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={edit.id ? t("common.edit") : t("common.add")}>
      <div className="space-y-3">
        <Field label={t("admin.access.kind")} hint={dyn(t, `admin.access.kindHint.${v.kind}`)}>
          <Select value={v.kind} onChange={(e) => setV({ ...v, kind: e.target.value })}>
            {KINDS.map((k) => (
              <option key={k} value={k}>
                {dyn(t, `access.kind.${k}`)}
              </option>
            ))}
          </Select>
        </Field>
        <Field label={t("admin.access.name")}>
          <Input value={v.name} maxLength={200} onChange={(e) => setV({ ...v, name: e.target.value })} />
        </Field>
        <Field label={t("admin.access.description")}>
          <Input value={v.description} maxLength={2000} onChange={(e) => setV({ ...v, description: e.target.value })} />
        </Field>
        {canNewGroup && (
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={newGroup !== null} onChange={(e) => setNewGroup(e.target.checked ? { ...emptyGroup, ou: groupOptions.data?.ous.length === 1 ? (groupOptions.data.ous[0] ?? "") : "", name: v.name.trim().slice(0, 64) } : null)} />
            {t("admin.access.newGroup")}
          </label>
        )}
        {withNewGroup && (
          <div className="space-y-2 rounded-lg border border-line p-3">
            <NewGroupFields v={newGroup} ous={groupOptions.data?.ous ?? []} onChange={setNewGroup} />
            <Field label={t("groups.ticket")} hint={t("groups.ticketHint")}>
              <Input inputMode="numeric" value={ticket} onChange={(e) => setTicket(e.target.value)} placeholder="1234" />
            </Field>
            <p className="text-xs text-muted">{t(groupOptions.data?.requires_approval ? "admin.access.newGroupApproval" : "admin.access.newGroupHint")}</p>
          </div>
        )}
        {WITH_GROUP.includes(v.kind) && !withNewGroup && (
          <Field label={t("directory.groupDn")} hint={v.kind === "ad_group" || v.kind === "printer" ? t("admin.access.groupHint") : t("admin.access.groupOptional")}>
            <Input value={v.group_dn ?? ""} onChange={(e) => setV({ ...v, group_dn: e.target.value })} placeholder="CN=…,OU=Groups,DC=…" />
          </Field>
        )}
        {WITH_PATH.includes(v.kind) && (
          <Field label={v.kind === "printer" ? t("admin.access.queue") : t("admin.access.path")}>
            <Input value={v.path ?? ""} maxLength={500} onChange={(e) => setV({ ...v, path: e.target.value })} placeholder="\\fs01.corp.local\share" />
          </Field>
        )}
        {v.kind === "application" && (
          <Field label={t("admin.access.program")} hint={t("admin.access.programHint")}>
            <Input value={v.program ?? ""} maxLength={300} onChange={(e) => setV({ ...v, program: e.target.value })} />
          </Field>
        )}
        {external && (
          <Field label={t("admin.access.extension")} hint={t("admin.access.extensionHint")}>
            {extensions.error ? (
              <ErrorBox error={extensions.error} />
            ) : (
              <Select value={v.extension_id ?? ""} onChange={(e) => setV({ ...v, extension_id: e.target.value || null })}>
                <option value="">{t("helpdesk.choose")}</option>
                {hooks.map((e) => (
                  <option key={e.id} value={e.id}>
                    {e.manifest.name}
                  </option>
                ))}
              </Select>
            )}
          </Field>
        )}
        {v.kind === "manual" && <p className="text-xs text-muted">{t("admin.access.manualHint")}</p>}
        <OwnerField
          id={v.owner_id}
          name={ownerName}
          onPick={(id, name) => {
            setV({ ...v, owner_id: id });
            setOwnerName(name);
          }}
        />
        {!withNewGroup && (
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={v.is_active} onChange={(e) => setV({ ...v, is_active: e.target.checked })} />
            {t("admin.access.active")}
          </label>
        )}
        {save.error && <ErrorBox error={save.error} />}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.cancel")}</Button>
          <Button variant="primary" onClick={() => save.mutate()} disabled={save.isPending || !v.name.trim() || !v.owner_id || (withNewGroup && (!newGroup.ou || !newGroup.name.trim()))}>
            {t("common.save")}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

const importTone: Record<string, Tone> = { new: "ok", exists: "muted", duplicate: "muted" };

/** Импорт папок из CSV: предпросмотр со сверкой групп в AD, потом создание. */
function ImportDialog({ onClose }: { onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [csv, setCsv] = useState("");
  const [owner, setOwner] = useState({ id: "", name: "" });
  const [preview, setPreview] = useState<ResourceImportResult | null>(null);
  const run = useMutation({
    mutationFn: (dry: boolean) => ok<ResourceImportResult>(api.POST("/api/admin/helpdesk/access/import", { body: { csv, owner_id: owner.id, dry_run: dry } })),
    onSuccess: (r, dry) => {
      setPreview(r);
      if (!dry) {
        void qc.invalidateQueries({ queryKey: ["access-resources-admin"] });
        void qc.invalidateQueries({ queryKey: ["access-resources"] });
      }
    },
  });
  const ready = preview?.rows.filter((r) => r.status === "new").length ?? 0;
  const readFile = (f: File | undefined) => {
    if (!f) return;
    // Выгрузка Excel «CSV» без UTF-8 — обычно windows-1251: сначала строгий UTF-8, иначе 1251.
    void f.arrayBuffer().then((buf) => {
      let s: string;
      try {
        s = new TextDecoder("utf-8", { fatal: true }).decode(buf);
      } catch {
        s = new TextDecoder("windows-1251").decode(buf);
      }
      setCsv(s);
      setPreview(null);
    });
  };
  return (
    <Dialog open wide onClose={onClose} title={t("admin.access.import")}>
      <div className="space-y-3">
        <p className="text-sm text-muted">{t("admin.access.importHint")}</p>
        <input type="file" accept=".csv,text/csv,text/plain" className="text-sm" onChange={(e) => readFile(e.target.files?.[0])} />
        <textarea
          rows={6}
          className={area}
          value={csv}
          onChange={(e) => {
            setCsv(e.target.value);
            setPreview(null);
          }}
          placeholder={"name;path;group\nБухгалтерия;\\\\fs01.corp.local\\buh;CORP\\FS-Buh"}
        />
        <OwnerField id={owner.id} name={owner.name} onPick={(id, name) => setOwner({ id, name })} />
        {run.error && <ErrorBox error={run.error} />}
        {preview && preview.created > 0 && <p className="text-sm text-ok">{t("admin.access.imported", { count: preview.created })}</p>}
        {preview && preview.rows.length > 0 && (
          <div className="max-h-80 overflow-auto rounded-lg border border-line">
            <table className="w-full text-xs">
              <thead className="border-b border-line text-left text-muted">
                <tr>
                  <th className="px-2 py-1 font-medium">#</th>
                  <th className="px-2 py-1 font-medium">{t("admin.access.name")}</th>
                  <th className="px-2 py-1 font-medium">{t("admin.access.path")}</th>
                  <th className="px-2 py-1 font-medium">{t("directory.groupDn")}</th>
                  <th className="px-2 py-1 font-medium" />
                </tr>
              </thead>
              <tbody>
                {preview.rows.map((r) => (
                  <tr key={r.line} className="border-b border-line align-top last:border-0">
                    <td className="px-2 py-1 text-muted">{r.line}</td>
                    <td className="px-2 py-1">{r.name}</td>
                    <td className="px-2 py-1 font-mono">{r.path ?? ""}</td>
                    <td className="px-2 py-1 font-mono">
                      {r.group_dn ?? r.group}
                    </td>
                    <td className="px-2 py-1">
                      <Badge tone={importTone[r.status] ?? "bad"}>{dyn(t, `admin.access.importStatus.${r.status}`)}</Badge>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
        <div className="flex justify-end gap-2">
          <Button onClick={onClose}>{t("common.close")}</Button>
          <Button disabled={run.isPending || !csv.trim() || !owner.id} onClick={() => run.mutate(true)}>
            {t("admin.access.preview")}
          </Button>
          <Button variant="primary" disabled={run.isPending || !preview || preview.created > 0 || ready === 0} onClick={() => run.mutate(false)}>
            {t("admin.access.importRun", { count: ready })}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

// ------------------------------------------------------------------ Робот исполнения

export function AccessRobotPage() {
  const { t } = useTranslation();
  const q = useQuery({ queryKey: ["access-robot"], queryFn: () => ok<RobotStatus>(api.GET("/api/admin/helpdesk/access/robot")), refetchInterval: 15_000 });
  return (
    <div className="mx-auto max-w-4xl space-y-4">
      <PageHeader title={t("admin.menu.accessRobot")} subtitle={t("admin.robot.intro")} />
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && <RobotView s={q.data} />}
    </div>
  );
}

function RobotView({ s }: { s: RobotStatus }) {
  const { t, i18n } = useTranslation();
  const me = useMe().data;
  const qc = useQueryClient();
  const manage = can(me, "directory.manage");
  const [v, setV] = useState<RobotSettings>(s.settings);
  const set = (q: RobotStatus) => {
    qc.setQueryData(["access-robot"], q);
    setV(q.settings);
  };
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: (b: RobotSettingsInput) => ok<RobotStatus>(api.PUT("/api/admin/helpdesk/access/robot", { body: b })),
    onSuccess: set,
  });
  const start = useMutation({
    mutationFn: () => ok<RobotStatus>(api.POST("/api/admin/helpdesk/access/robot/start")),
    onSuccess: set,
  });
  const stop = useMutation({
    mutationFn: () => ok<RobotStatus>(api.POST("/api/admin/helpdesk/access/robot/stop")),
    onSuccess: set,
  });
  const stat = (label: string, n: number, tone?: string) => (
    <Card className="p-3">
      <div className="text-xs text-muted">{label}</div>
      <div className={`text-xl font-semibold ${tone ?? ""}`}>{n}</div>
    </Card>
  );
  return (
    <>
      <Card className="flex flex-wrap items-center gap-3 p-4">
        <Badge tone={s.settings.stopped ? "bad" : s.settings.auto_grant ? "ok" : "muted"}>
          {s.settings.stopped ? t("admin.robot.stopped") : s.settings.auto_grant ? t("admin.robot.auto") : t("admin.robot.manualOnly")}
        </Badge>
        <span className="text-sm text-muted">{t("admin.robot.limitNow", { n: s.last_hour, max: s.settings.max_per_hour })}</span>
        <span className="ml-auto">
          {s.settings.stopped ? (
            manage && (
              <Button variant="primary" disabled={start.isPending} onClick={() => start.mutate()}>
                {t("admin.robot.resume")}
              </Button>
            )
          ) : (
            <Button variant="danger" disabled={stop.isPending} onClick={() => stop.mutate()}>
              {t("admin.robot.stop")}
            </Button>
          )}
        </span>
      </Card>
      {(stop.error || start.error || save.error) && <ErrorBox error={stop.error ?? start.error ?? save.error} />}
      <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
        {stat(t("admin.robot.queued"), s.queued)}
        {stat(t("admin.robot.running"), s.running)}
        {stat(t("admin.robot.lastHour"), s.last_hour)}
        {stat(t("admin.robot.failed"), s.failed, s.failed > 0 ? "text-bad" : "")}
      </div>
      {manage && (
        <Card className="space-y-3 p-4">
          <label className="flex items-center gap-2 text-sm">
            <input type="checkbox" checked={v.auto_grant} onChange={(e) => setV({ ...v, auto_grant: e.target.checked })} />
            {t("admin.robot.autoGrant")}
          </label>
          <p className="text-xs text-muted">{t("admin.robot.autoGrantHint")}</p>
          <Field label={t("admin.robot.maxPerHour")}>
            <Input type="number" min={1} max={1000} value={v.max_per_hour} onChange={(e) => setV({ ...v, max_per_hour: Number(e.target.value) || 1 })} />
          </Field>
          <Field label={t("admin.robot.massThreshold")} hint={t("admin.robot.massThresholdHint")}>
            <Input type="number" min={1} max={1000} value={v.mass_threshold} onChange={(e) => setV({ ...v, mass_threshold: Number(e.target.value) || 1 })} />
          </Field>
          <div className="flex justify-end">
            <Button variant="primary" disabled={save.isPending} onClick={() => save.mutate({ auto_grant: v.auto_grant, max_per_hour: v.max_per_hour, mass_threshold: v.mass_threshold })}>
              {t("common.save")}
            </Button>
          </div>
        </Card>
      )}
      <section>
        <h2 className="mb-2 text-sm font-semibold text-muted">{t("admin.robot.recent")}</h2>
        {s.recent.length === 0 ? (
          <Empty>{t("admin.robot.recentEmpty")}</Empty>
        ) : (
          <Card className="overflow-x-auto">
            <table className="w-full text-sm">
              <tbody>
                {s.recent.map((e, i) => (
                  <tr key={`${e.request_id}-${i}`} className="border-b border-line last:border-0">
                    <td className="px-3 py-1.5 text-xs whitespace-nowrap text-muted">{formatDate(e.created_at, i18n.language)}</td>
                    <td className="px-3 py-1.5">{dyn(t, `access.event.${e.action}`)}</td>
                    <td className="px-3 py-1.5">
                      {e.resource_name} · {e.person_name ?? "—"}
                    </td>
                    <td className="px-3 py-1.5 text-right">
                      <TicketLink number={e.ticket_number} className="font-mono text-xs text-accent">
                        #{e.ticket_number}
                      </TicketLink>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </Card>
        )}
      </section>
    </>
  );
}

// ------------------------------------------------------------------ Принтеры

const adTone: Record<string, Tone> = { ok: "ok", found: "accent", missing: "bad", absent: "muted" };
const serverTone: Record<string, Tone> = { ok: "ok", ip_mismatch: "bad", other_name: "accent", missing: "bad" };

export function PrintersPage() {
  const { t } = useTranslation();
  const [check, setCheck] = useState(false);
  const q = useQuery({
    queryKey: ["printers", check],
    queryFn: () => ok<PrinterTable>(api.GET("/api/admin/helpdesk/printers", { params: { query: { check } } })),
  });
  return (
    <div className="mx-auto max-w-6xl space-y-4">
      <PageHeader title={t("admin.menu.printers")} subtitle={t("admin.printers.intro")}>
        <Button onClick={() => setCheck(true)} disabled={q.isFetching}>
          {t("admin.printers.check")}
        </Button>
        <a href="/api/admin/helpdesk/printers/export" download>
          <Button>{t("admin.printers.export")}</Button>
        </a>
      </PageHeader>
      {q.error && <ErrorBox error={q.error} onRetry={() => void q.refetch()} />}
      {q.isPending && <Spinner />}
      {q.data && !q.data.has_type && <Empty>{t("admin.printers.noType")}</Empty>}
      {q.data && q.data.has_type && q.data.rows.length === 0 && <Empty>{t("admin.printers.empty")}</Empty>}
      {q.data && (
        <p className="text-sm text-muted">
          {q.data.servers.length > 0 ? t("admin.printers.servers", { list: q.data.servers.join(", ") }) : t("admin.printers.noServers")}
        </p>
      )}
      {q.data && q.data.rows.length > 0 && (
        <Card className="overflow-x-auto">
          <table className="w-full text-sm">
            <thead className="border-b border-line text-left text-xs text-muted">
              <tr>
                <th className="px-3 py-2 font-medium">{t("admin.printers.room")}</th>
                <th className="px-3 py-2 font-medium">{t("admin.printers.model")}</th>
                <th className="px-3 py-2 font-medium">IP</th>
                <th className="px-3 py-2 font-medium">MAC</th>
                <th className="px-3 py-2 font-medium">{t("admin.printers.queue")}</th>
                <th className="px-3 py-2 font-medium">{t("admin.printers.group")}</th>
                {q.data.checked && <th className="px-3 py-2 font-medium">AD</th>}
                {q.data.servers.length > 0 && <th className="px-3 py-2 font-medium">{t("admin.printers.server")}</th>}
              </tr>
            </thead>
            <tbody>
              {q.data.rows.map((r) => (
                <tr key={r.asset_id} className="border-b border-line align-top last:border-0">
                  <td className="px-3 py-2">
                    <div>{r.room ?? "—"}</div>
                    {r.site_name && <div className="text-xs text-muted">{r.site_name}</div>}
                  </td>
                  <td className="px-3 py-2">
                    <div>{r.model ?? "—"}</div>
                    <div className="text-xs text-muted">{r.name}</div>
                  </td>
                  <td className="px-3 py-2 font-mono text-xs">{r.ip ?? ""}</td>
                  <td className="px-3 py-2 font-mono text-xs">{r.mac ?? ""}</td>
                  <td className="px-3 py-2 font-mono text-xs">
                    {r.queue ?? r.proposed_queue ?? ""}
                    {!r.queue && r.proposed_queue && <div className="font-sans text-muted">{t("admin.printers.proposed")}</div>}
                  </td>
                  <td className="px-3 py-2 font-mono text-xs">
                    <span className="inline-flex items-center gap-1">
                      {r.proposed_group ?? ""}
                      {r.proposed_group && <CopyButton value={r.proposed_group} label={t("admin.printers.copyGroup")} />}
                    </span>
                    {r.resource_id && <div className="font-sans text-ok">{t("admin.printers.hasResource")}</div>}
                  </td>
                  {q.data.checked && (
                    <td className="px-3 py-2">
                      {r.ad && <Badge tone={adTone[r.ad] ?? "muted"}>{dyn(t, `admin.printers.ad.${r.ad}`)}</Badge>}
                      {r.found_dn && <div className="mt-1 font-mono text-xs text-muted">{r.found_dn}</div>}
                    </td>
                  )}
                  {q.data.servers.length > 0 && (
                    <td className="px-3 py-2">
                      {r.server && <Badge tone={serverTone[r.server] ?? "muted"}>{dyn(t, `admin.printers.serverState.${r.server}`)}</Badge>}
                      {r.server_queue && <div className="mt-1 font-mono text-xs text-muted">{r.server_queue}</div>}
                      {r.server_ip && r.server_ip !== r.ip && <div className="font-mono text-xs text-bad">IP {r.server_ip}</div>}
                    </td>
                  )}
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}
      {q.data && q.data.orphan_queues.length > 0 && (
        <Card className="overflow-x-auto">
          <h2 className="px-3 pt-3 text-sm font-semibold">{t("admin.printers.orphans", { n: q.data.orphan_queues.length })}</h2>
          <table className="w-full text-sm">
            <thead className="border-b border-line text-left text-xs text-muted">
              <tr>
                <th className="px-3 py-2 font-medium">{t("admin.printers.server")}</th>
                <th className="px-3 py-2 font-medium">{t("admin.printers.queue")}</th>
                <th className="px-3 py-2 font-medium">IP</th>
                <th className="px-3 py-2 font-medium">{t("admin.printers.driver")}</th>
                <th className="px-3 py-2 font-medium">{t("admin.printers.group")}</th>
              </tr>
            </thead>
            <tbody>
              {q.data.orphan_queues.map((o) => (
                <tr key={`${o.server}-${o.queue}`} className="border-b border-line align-top last:border-0">
                  <td className="px-3 py-2 font-mono text-xs">{o.server}</td>
                  <td className="px-3 py-2 font-mono text-xs">{o.queue}</td>
                  <td className="px-3 py-2 font-mono text-xs">{o.ip ?? ""}</td>
                  <td className="px-3 py-2 text-xs">{o.driver ?? ""}</td>
                  <td className="px-3 py-2 font-mono text-xs">
                    {o.group ?? ""}
                    {o.ad && (
                      <div className="font-sans">
                        <Badge tone={o.ad === "found" ? "ok" : "muted"}>{dyn(t, `admin.printers.ad.${o.ad === "found" ? "ok" : "absent"}`)}</Badge>
                      </div>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </Card>
      )}
    </div>
  );
}
