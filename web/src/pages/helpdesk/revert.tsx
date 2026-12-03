// «Вернуть» у операции каталога: обратная операция с теми же проверками права, области и согласования
// (ADR-0007, этап 5). Объект изменили вне Pult — сервер показывает различия, откат — только после подтверждения.
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type OperationView, type RevertOutcome } from "../../api/client";
import { Button, Dialog, ErrorBox, Field, Input } from "../../ui";

const newKey = () => (globalThis.crypto?.randomUUID ? globalThis.crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`);

type Revertible = Pick<OperationView, "id" | "number" | "revertible" | "reverts_number" | "reverted_by">;

/** Подписи «Откат операции №N» и «Откачена». */
export function RevertInfo({ o }: { o: Pick<OperationView, "reverts_number" | "reverted_by"> }) {
  const { t } = useTranslation();
  if (o.reverts_number == null && !o.reverted_by) return null;
  return (
    <div className="text-xs text-muted">
      {o.reverts_number != null && t("revert.reverts", { n: o.reverts_number })}
      {o.reverts_number != null && o.reverted_by && " · "}
      {o.reverted_by && t("revert.reverted")}
    </div>
  );
}

/** Кнопка «Вернуть» и окно отката. Показывается, если операция обратима и ещё не откачена. */
export function RevertButton({ o, onDone }: { o: Revertible; onDone?: () => void }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  if (!o.revertible) return null;
  return (
    <>
      <Button className="mt-1" onClick={() => setOpen(true)}>
        {t("revert.button")}
      </Button>
      {open && <RevertDialog o={o} onClose={() => setOpen(false)} onDone={() => onDone?.()} />}
    </>
  );
}

function RevertDialog({ o, onClose, onDone }: { o: Revertible; onClose: () => void; onDone: () => void }) {
  const { t } = useTranslation();
  const qc = useQueryClient();
  const [key] = useState(newKey);
  const [comment, setComment] = useState("");
  const [sure, setSure] = useState(false);
  const revert = useMutation({
    // `confirm` — хеш показанных различий: изменились — сервер вернёт новые.
    mutationFn: (confirm: string | null) =>
      ok<RevertOutcome>(
        api.POST("/api/directory/operations/{id}/revert", {
          params: { path: { id: o.id } },
          body: { comment: comment.trim(), idempotency_key: key, confirm, ticket_number: null },
        }),
      ),
    onSuccess: (r) => {
      if (!r.operation) return;
      void qc.invalidateQueries({ queryKey: ["directory-ops"] });
      void qc.invalidateQueries({ queryKey: ["directory-op"] });
      void qc.invalidateQueries({ queryKey: ["ad-group"] });
      void qc.invalidateQueries({ queryKey: ["ad-changes"] });
      void qc.invalidateQueries({ queryKey: ["ad-account"] });
      onDone();
      if (r.notes.length === 0) onClose();
    },
  });
  const r = revert.data;
  const queued = !!r?.operation;
  const drift = r && !r.operation ? r.drift : [];
  return (
    <Dialog open onClose={onClose} title={t("revert.title", { n: o.number })} wide={drift.length > 0}>
      <div className="space-y-3 text-sm">
        {queued ? (
          <>
            <p>{t("revert.queued")}</p>
            <Notes notes={r?.notes ?? []} />
            <div className="flex justify-end">
              <Button onClick={onClose}>{t("common.close")}</Button>
            </div>
          </>
        ) : (
          <>
            <p className="text-muted">{t("revert.hint", { n: o.number })}</p>
            <Field label={t("revert.comment")}>
              <Input value={comment} maxLength={1500} onChange={(e) => setComment(e.target.value)} disabled={drift.length > 0} />
            </Field>
            {drift.length > 0 ? (
              <div className="space-y-2">
                <div className="font-medium text-bad">{t("revert.driftTitle")}</div>
                <p className="text-xs text-muted">{t("revert.driftHint")}</p>
                <div className="overflow-x-auto">
                  <table className="w-full text-xs">
                    <thead>
                      <tr className="text-left text-muted">
                        <th className="py-1 pr-2 font-normal">{t("revert.field")}</th>
                        <th className="py-1 pr-2 font-normal">{t("revert.expected")}</th>
                        <th className="py-1 font-normal">{t("revert.actual")}</th>
                      </tr>
                    </thead>
                    <tbody>
                      {drift.map((d, i) => (
                        <tr key={i} className="border-t border-line align-top">
                          <td className="py-1 pr-2 break-all">{d.field}</td>
                          <td className="py-1 pr-2 break-all">{d.expected}</td>
                          <td className="py-1 break-all">{d.actual}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
                <Notes notes={r?.notes ?? []} />
              </div>
            ) : (
              <label className="flex items-center gap-2">
                <input type="checkbox" checked={sure} onChange={(e) => setSure(e.target.checked)} />
                {t("revert.sure")}
              </label>
            )}
            {revert.error ? <ErrorBox error={revert.error} /> : null}
            <div className="flex justify-end gap-2">
              <Button onClick={onClose}>{t("common.cancel")}</Button>
              {drift.length > 0 ? (
                <Button variant="primary" disabled={revert.isPending} onClick={() => revert.mutate(r?.drift_hash ?? null)}>
                  {t("revert.force")}
                </Button>
              ) : (
                <Button variant="primary" disabled={!sure || revert.isPending} onClick={() => revert.mutate(null)}>
                  {t("revert.button")}
                </Button>
              )}
            </div>
          </>
        )}
      </div>
    </Dialog>
  );
}

function Notes({ notes }: { notes: string[] }) {
  const { t } = useTranslation();
  if (notes.length === 0) return null;
  return (
    <div className="space-y-1">
      <div className="text-xs font-medium">{t("revert.notes")}</div>
      <ul className="list-disc pl-5 text-xs text-muted">
        {notes.map((n, i) => (
          <li key={i}>{n}</li>
        ))}
      </ul>
    </div>
  );
}
