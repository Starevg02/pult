// Сценарии робота (ADR-0008, Р2–Р3): редактор шагов, параметров и условий, предпросмотр по заявке, версии, типовые сценарии.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type Category, type ResourceView, type Scenario, type ScenarioCatalog, type StepDef, type StepPreview } from "../../api/client";
import { Badge, Button, Card, Dialog, Empty, ErrorBox, Field, Input, PageHeader, Select, Spinner } from "../../ui";
import { dyn } from "../helpdesk/helpdeskUtil";
import { PersonPicker } from "../helpdesk/NewTicketPage";
import { PreviewList } from "../helpdesk/scenarios";
import { kindLabel } from "../helpdesk/scenarioUtil";

/** Источник значения параметра — как в `pult_helpdesk::scenario::Source`. */
type Src = { from: "const"; value: unknown } | { from: "field"; key: string } | { from: "ticket"; key: string };
type Step = { uid: number; kind: string; title: string; params: Record<string, Src>; when?: string };
type FormField = { key: string; label: string; type: string };
type ParamInfo = ScenarioCatalog["kinds"][number]["params"][number];

const PLACEHOLDERS = ["{{ticket.number}}", "{{ticket.title}}", "{{ticket.requester}}", "{{ticket.room}}", "{{scenario}}", "{{field.…}}"];
const area = "w-full rounded-lg border border-line bg-paper px-3 py-2 text-sm";

let seq = 0;
const uid = () => ++seq;

const toSteps = (s: StepDef[]): Step[] => s.map((x) => ({ uid: uid(), kind: x.kind, title: x.title ?? "", params: (x.params ?? {}) as unknown as Record<string, Src>, when: x.when ?? undefined }));
const fromSteps = (s: Step[]): StepDef[] => s.map((x) => ({ kind: x.kind, title: x.title.trim(), params: x.params as unknown as StepDef["params"], ...(x.when ? { when: x.when } : {}) }));

/** Значение-константа по типу параметра. */
function ConstInput({ p, value, onChange, profiles, resources }: { p: ParamInfo; value: unknown; onChange: (v: unknown) => void; profiles: ScenarioCatalog["profiles"]; resources: ResourceView[] }) {
  const { t } = useTranslation();
  const [pick, setPick] = useState(false);
  const str = typeof value === "string" ? value : "";
  switch (p.ty) {
    case "bool":
      return <input type="checkbox" aria-label={dyn(t, `scenario.param.${p.name}`)} checked={value === true} onChange={(e) => onChange(e.target.checked)} />;
    case "int":
      return <Input type="number" value={typeof value === "number" ? value : ""} onChange={(e) => onChange(e.target.value === "" ? undefined : Number(e.target.value))} />;
    case "date":
      return <Input type="date" value={str} onChange={(e) => onChange(e.target.value || undefined)} />;
    case "choice":
      return (
        <Select value={str} onChange={(e) => onChange(e.target.value || undefined)}>
          <option value="">{t("helpdesk.choose")}</option>
          {p.choices.map((c) => (
            <option key={c} value={c}>
              {dyn(t, `scenario.choice.${c}`)}
            </option>
          ))}
        </Select>
      );
    case "profile":
      return (
        <Select value={str} onChange={(e) => onChange(e.target.value || undefined)}>
          <option value="">{t("helpdesk.choose")}</option>
          {profiles.map((x) => (
            <option key={x.id} value={x.id}>
              {x.name}
            </option>
          ))}
        </Select>
      );
    case "resource":
      return (
        <Select value={str} onChange={(e) => onChange(e.target.value || undefined)}>
          <option value="">{t("helpdesk.choose")}</option>
          {resources.map((x) => (
            <option key={x.id} value={x.id}>
              {x.name}
            </option>
          ))}
        </Select>
      );
    case "resources": {
      const set = new Set(Array.isArray(value) ? (value as string[]) : []);
      return (
        <div className="max-h-40 space-y-1 overflow-auto rounded-lg border border-line p-2">
          {resources.map((x) => (
            <label key={x.id} className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={set.has(x.id)}
                onChange={(e) => {
                  const next = new Set(set);
                  if (e.target.checked) next.add(x.id);
                  else next.delete(x.id);
                  onChange(next.size ? [...next] : undefined);
                }}
              />
              {x.name}
            </label>
          ))}
        </div>
      );
    }
    case "groups":
      return (
        <textarea
          rows={3}
          className={`${area} font-mono`}
          placeholder={t("scenario.listHint")}
          defaultValue={Array.isArray(value) ? (value as string[]).join("\n") : ""}
          onBlur={(e) => {
            const list = e.target.value
              .split("\n")
              .map((s) => s.trim())
              .filter(Boolean);
            onChange(list.length ? list : undefined);
          }}
        />
      );
    case "attributes": {
      const obj = value && typeof value === "object" ? (value as Record<string, string>) : {};
      return (
        <textarea
          rows={3}
          className={`${area} font-mono`}
          placeholder={t("scenario.attrsHint")}
          defaultValue={Object.entries(obj)
            .map(([k, v]) => `${k}=${v}`)
            .join("\n")}
          onBlur={(e) => {
            const out: Record<string, string> = {};
            for (const line of e.target.value.split("\n")) {
              const at = line.indexOf("=");
              if (at > 0) out[line.slice(0, at).trim()] = line.slice(at + 1).trim();
            }
            onChange(Object.keys(out).length ? out : undefined);
          }}
        />
      );
    }
    case "person":
      return pick ? (
        <PersonPicker
          value={null}
          onPick={(x) => {
            if (x) onChange(x.id);
            setPick(false);
          }}
        />
      ) : (
        <Button onClick={() => setPick(true)}>{str ? `${str.slice(0, 8)}…` : t("helpdesk.choose")}</Button>
      );
    default:
      return <Input value={str} onChange={(e) => onChange(e.target.value || undefined)} />;
  }
}

function ParamRow({ p, src, onChange, form, cat, resources }: { p: ParamInfo; src: Src | undefined; onChange: (s: Src | undefined) => void; form: FormField[]; cat: ScenarioCatalog; resources: ResourceView[] }) {
  const { t } = useTranslation();
  // Поле формы и поле заявки — для простых типов и профиля (по названию); списки, ресурсы, получатели — константы.
  const fromFields = ["text", "template", "person", "date", "bool", "profile"].includes(p.ty) && !p.const_only;
  const from = src?.from ?? "const";
  return (
    <div className="grid gap-2 md:grid-cols-[10rem_9rem_1fr] md:items-start">
      <span className="pt-2 text-sm">
        {dyn(t, `scenario.param.${p.name}`)}
        {p.required && " *"}
      </span>
      <Select
        aria-label={t("scenario.sourceLabel")}
        value={from}
        disabled={!fromFields}
        onChange={(e) => {
          const f = e.target.value;
          onChange(f === "field" ? { from: "field", key: form[0]?.key ?? "" } : f === "ticket" ? { from: "ticket", key: cat.ticket_keys[0]?.key ?? "" } : undefined);
        }}
      >
        <option value="const">{t("scenario.src.const")}</option>
        {form.length > 0 && <option value="field">{t("scenario.src.field")}</option>}
        <option value="ticket">{t("scenario.src.ticket")}</option>
      </Select>
      {src?.from === "field" ? (
        <Select value={src.key} onChange={(e) => onChange({ from: "field", key: e.target.value })}>
          {form.map((f) => (
            <option key={f.key} value={f.key}>
              {f.label} ({f.type})
            </option>
          ))}
        </Select>
      ) : src?.from === "ticket" ? (
        <Select value={src.key} onChange={(e) => onChange({ from: "ticket", key: e.target.value })}>
          {cat.ticket_keys.map((k) => (
            <option key={k.key} value={k.key}>
              {dyn(t, `scenario.ticketKey.${k.key}`)}
            </option>
          ))}
        </Select>
      ) : (
        <div>
          <ConstInput p={p} value={src?.from === "const" ? src.value : undefined} onChange={(v) => onChange(v === undefined ? undefined : { from: "const", value: v })} profiles={cat.profiles} resources={resources} />
          {p.ty === "template" && (
            <div className="mt-1 text-xs text-muted">
              {t("scenario.placeholders")} <span className="font-mono">{PLACEHOLDERS.join(" ")}</span>
            </div>
          )}
        </div>
      )}
      {/* Целевая OU переноса: константой; из поля формы — только после шага согласования (проверяет сервер). */}
      {p.name === "ou" && <div className="text-xs text-muted md:col-span-3">{t("scenario.ouHint")}</div>}
    </div>
  );
}

function StepCard({ s, i, total, set, move, remove, form, cat, resources }: { s: Step; i: number; total: number; set: (s: Step) => void; move: (d: number) => void; remove: () => void; form: FormField[]; cat: ScenarioCatalog; resources: ResourceView[] }) {
  const { t } = useTranslation();
  const info = cat.kinds.find((k) => k.kind === s.kind);
  // Условие — поле формы (не «Сотрудник»); у согласования условия нет.
  const conds = form.filter((f) => f.type !== "person");
  return (
    <Card className="space-y-2 p-3">
      <div className="grid gap-2 md:grid-cols-[2rem_1fr_1fr_auto] md:items-center">
        <span className="font-mono text-sm text-muted">{i + 1}.</span>
        <Select aria-label={t("scenario.stepKind")} value={s.kind} onChange={(e) => set({ uid: s.uid, kind: e.target.value, title: s.title, params: {}, when: e.target.value === "approval" ? undefined : s.when })}>
          {cat.kinds.map((k) => (
            <option key={k.kind} value={k.kind}>
              {kindLabel(t, k.kind)}
            </option>
          ))}
        </Select>
        <Input aria-label={t("scenario.stepTitle")} placeholder={t("scenario.stepTitle")} maxLength={200} value={s.title} onChange={(e) => set({ ...s, title: e.target.value })} />
        <div className="flex gap-1">
          <Button variant="ghost" aria-label={t("scenario.up")} disabled={i === 0} onClick={() => move(-1)}>
            ↑
          </Button>
          <Button variant="ghost" aria-label={t("scenario.down")} disabled={i === total - 1} onClick={() => move(1)}>
            ↓
          </Button>
          <Button variant="ghost" aria-label={t("scenario.remove")} onClick={remove}>
            ×
          </Button>
        </div>
      </div>
      {info?.params.map((p) => (
        <ParamRow
          key={`${s.kind}-${p.name}`}
          p={p}
          src={s.params[p.name]}
          form={form}
          cat={cat}
          resources={resources}
          onChange={(v) => {
            const params = Object.fromEntries(Object.entries(s.params).filter(([k]) => k !== p.name));
            if (v !== undefined) params[p.name] = v;
            set({ ...s, params });
          }}
        />
      ))}
      {s.kind !== "approval" && (conds.length > 0 || s.when) && (
        <div className="grid gap-2 md:grid-cols-[10rem_1fr] md:items-center">
          <span className="text-sm">{t("scenario.when")}</span>
          <Select aria-label={t("scenario.when")} value={s.when ?? ""} onChange={(e) => set({ ...s, when: e.target.value || undefined })}>
            <option value="">{t("scenario.whenAlways")}</option>
            {s.when && !conds.some((f) => f.key === s.when) && <option value={s.when}>{s.when}</option>}
            {conds.map((f) => (
              <option key={f.key} value={f.key}>
                {t("scenario.whenField", { label: f.label })}
              </option>
            ))}
          </Select>
        </div>
      )}
    </Card>
  );
}

function ScenarioDialog({ value, cat, onClose }: { value: Scenario | "new"; cat: ScenarioCatalog; onClose: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const x = value === "new" ? null : value;
  const cats = useQuery({ queryKey: ["admin-categories"], queryFn: () => ok<Category[]>(api.GET("/api/helpdesk/categories", { params: { query: { all: true } } })) });
  const resources = useQuery({ queryKey: ["admin-access-resources"], queryFn: () => ok<ResourceView[]>(api.GET("/api/admin/helpdesk/access/resources")) });
  const [f, setF] = useState({ name: x?.name ?? "", description: x?.description ?? "", category_id: x?.category_id ?? "", is_active: x?.is_active ?? true });
  const [steps, setSteps] = useState<Step[]>(x ? toSteps(x.steps) : [{ uid: uid(), kind: "checklist", title: "", params: {} }]);
  const [ticket, setTicket] = useState("");
  const form = ((cats.data?.find((c) => c.id === f.category_id)?.form_schema ?? []) as unknown as FormField[]).filter((ff) => ff.key);
  const body = { ...f, name: f.name.trim(), category_id: f.category_id || null, steps: fromSteps(steps) };
  const done = () => {
    void qc.invalidateQueries({ queryKey: ["admin-scenarios"] });
    onClose();
  };
  const save = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: () => (x ? ok(api.PUT("/api/admin/helpdesk/scenarios/{id}", { params: { path: { id: x.id } }, body })) : ok(api.POST("/api/admin/helpdesk/scenarios", { body }))),
    onSuccess: done,
  });
  const del = useMutation({
    mutationFn: () => ok(api.DELETE("/api/admin/helpdesk/scenarios/{id}", { params: { path: { id: x?.id ?? "" } } })),
    onSuccess: done,
  });
  // Копия — свой сценарий (не типовой), выключенный: его можно менять, не трогая исходный.
  const copy = useMutation({
    meta: { toast: t("common.saved") },
    mutationFn: () => ok(api.POST("/api/admin/helpdesk/scenarios", { body: { ...body, name: `${body.name} ${t("scenario.copySuffix")}`.slice(0, 200), is_active: false } })),
    onSuccess: done,
  });
  const preview = useMutation({
    mutationFn: () => ok<StepPreview[]>(api.POST("/api/helpdesk/scenarios/preview", { body: { ticket_number: Number(ticket), steps: body.steps, category_id: body.category_id } })),
  });
  const setStep = (i: number, s: Step) => setSteps(steps.map((v, n) => (n === i ? s : v)));
  const move = (i: number, d: number) => {
    const next = [...steps];
    const [s] = next.splice(i, 1);
    if (!s) return;
    next.splice(i + d, 0, s);
    setSteps(next);
  };
  return (
    <Dialog open onClose={onClose} title={x ? x.name : t("scenario.new")} wide>
      <div className="space-y-3">
        <div className="grid gap-3 md:grid-cols-2">
          <Field label={t("scenario.name")}>
            <Input maxLength={200} value={f.name} onChange={(e) => setF({ ...f, name: e.target.value })} />
          </Field>
          <Field label={t("scenario.category")} hint={t("scenario.categoryHint")}>
            <Select value={f.category_id} onChange={(e) => setF({ ...f, category_id: e.target.value })}>
              <option value="">{t("scenario.noCategory")}</option>
              {cats.data?.map((c) => (
                <option key={c.id} value={c.id}>
                  {c.name}
                </option>
              ))}
            </Select>
          </Field>
        </div>
        <Field label={t("scenario.description")}>
          <textarea rows={2} maxLength={2000} className={area} value={f.description} onChange={(e) => setF({ ...f, description: e.target.value })} />
        </Field>
        {x?.code && <p className="rounded-lg border border-line p-2 text-sm">{t("scenario.typicalHint")}</p>}
        <label className="flex items-center gap-2 text-sm">
          <input type="checkbox" checked={f.is_active} onChange={(e) => setF({ ...f, is_active: e.target.checked })} /> {t("scenario.active")}
        </label>
        <div className="space-y-2">
          <div className="text-sm font-medium">{t("scenario.steps")}</div>
          {x && <p className="text-xs text-muted">{t("scenario.versionHint")}</p>}
          <p className="text-xs text-muted">{t("scenario.targetHint")}</p>
          <p className="text-xs text-muted">{t("scenario.conditionHint")}</p>
          {steps.map((s, i) => (
            <StepCard key={s.uid} s={s} i={i} total={steps.length} set={(v) => setStep(i, v)} move={(d) => move(i, d)} remove={() => setSteps(steps.filter((_, n) => n !== i))} form={form} cat={cat} resources={resources.data ?? []} />
          ))}
          <Button variant="ghost" disabled={steps.length >= 50} onClick={() => setSteps([...steps, { uid: uid(), kind: "checklist", title: "", params: {} }])}>
            {t("scenario.addStep")}
          </Button>
        </div>
        <Card className="space-y-2 p-3">
          <div className="text-sm font-medium">{t("scenario.preview")}</div>
          <p className="text-xs text-muted">{t("scenario.previewHint")}</p>
          <div className="flex gap-2">
            <Input aria-label={t("scenario.previewTicket")} placeholder={t("scenario.previewTicket")} inputMode="numeric" value={ticket} onChange={(e) => setTicket(e.target.value.replace(/\D/g, ""))} />
            <Button disabled={!ticket || preview.isPending} onClick={() => preview.mutate()}>
              {t("scenario.preview")}
            </Button>
          </div>
          {preview.data && <PreviewList rows={preview.data} />}
          {preview.error && <ErrorBox error={preview.error} />}
        </Card>
        {(save.error || del.error || copy.error) && <ErrorBox error={save.error ?? del.error ?? copy.error} />}
        <div className="flex flex-wrap justify-end gap-2">
          {x && x.runs === 0 && (
            <Button variant="danger" className="mr-auto" disabled={del.isPending} onClick={() => window.confirm(t("scenario.deleteConfirm")) && del.mutate()}>
              {t("common.delete")}
            </Button>
          )}
          {x && (
            <Button variant="ghost" disabled={copy.isPending || !f.name.trim() || steps.length === 0} onClick={() => copy.mutate()}>
              {t("scenario.copy")}
            </Button>
          )}
          <Button variant="ghost" onClick={onClose}>
            {t("common.cancel")}
          </Button>
          <Button variant="primary" disabled={save.isPending || !f.name.trim() || steps.length === 0} onClick={() => save.mutate()}>
            {t("common.save")}
          </Button>
        </div>
      </div>
    </Dialog>
  );
}

export function ScenariosAdminPage() {
  const { t } = useTranslation();
  const list = useQuery({ queryKey: ["admin-scenarios"], queryFn: () => ok<Scenario[]>(api.GET("/api/admin/helpdesk/scenarios")) });
  const cat = useQuery({ queryKey: ["scenario-catalog"], queryFn: () => ok<ScenarioCatalog>(api.GET("/api/admin/helpdesk/scenarios/catalog")) });
  const [edit, setEdit] = useState<Scenario | "new" | null>(null);
  return (
    <div className="mx-auto max-w-5xl space-y-4">
      <PageHeader title={t("admin.menu.scenarios")} subtitle={t("scenario.intro")}>
        <Button variant="primary" disabled={!cat.data} onClick={() => setEdit("new")}>
          {t("scenario.new")}
        </Button>
      </PageHeader>
      <p className="text-sm text-muted">{t("scenario.robotRoleHint")}</p>
      {(list.error || cat.error) && <ErrorBox error={list.error ?? cat.error} onRetry={() => void list.refetch()} />}
      {list.isPending && <Spinner />}
      {list.data?.length === 0 && <Empty>{t("scenario.empty")}</Empty>}
      <div className="space-y-2">
        {list.data?.map((s) => (
          <button key={s.id} type="button" className="block w-full text-left" onClick={() => setEdit(s)}>
            <Card className="p-3 hover:bg-hover">
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{s.name}</span>
                {s.code && <Badge tone="accent">{t("scenario.typical")}</Badge>}
                <Badge tone={s.is_active ? "ok" : "muted"}>{s.is_active ? t("scenario.active") : t("scenario.inactive")}</Badge>
                <span className="ml-auto text-xs text-muted">
                  {t("scenario.version", { n: s.version })} · {t("scenario.runs", { n: s.runs })}
                </span>
              </div>
              {s.description && <div className="text-sm text-muted">{s.description}</div>}
              <div className="mt-1 text-xs text-muted">{s.steps.map((x, i) => `${i + 1}. ${x.title || kindLabel(t, x.kind)}`).join(" · ")}</div>
            </Card>
          </button>
        ))}
      </div>
      {edit && cat.data && <ScenarioDialog value={edit} cat={cat.data} onClose={() => setEdit(null)} />}
    </div>
  );
}
