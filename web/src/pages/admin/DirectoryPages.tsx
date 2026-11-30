// Админка: запись в AD (учётка записи, разрешённые OU, группы и атрибуты).
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type DirectoryConfig } from "../../api/client";
import { Badge, Button, Card, ErrorBox, Field, Input, PageHeader, Spinner } from "../../ui";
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
  return <DirectoryForm data={q.data} />;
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
