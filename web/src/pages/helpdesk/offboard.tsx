// «Переместить» и «Уволить»: перенос учётки AD между разрешёнными OU и увольнение (отключить, убрать из групп
// области записи, описание «Уволен ДД.ММ.ГГГГ, заявка #N», архивная OU) — всегда после согласования вторым
// человеком. Удаления учётки в Pult нет: её удаляет администратор домена.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { api, ok, type AccountView, type OperationView, type Person } from "../../api/client";
import { Button, Dialog, ErrorBox, Field, Input, Select, Spinner } from "../../ui";
import { PersonPicker } from "./NewTicketPage";

const newKey = () => (globalThis.crypto?.randomUUID ? globalThis.crypto.randomUUID() : `${Date.now()}-${Math.random().toString(36).slice(2)}`);

function useAccount(person: string | null | undefined) {
  return useQuery({
    queryKey: ["ad-account", person],
    queryFn: () => ok<AccountView>(api.GET("/api/directory/persons/{id}/account", { params: { path: { id: person ?? "" } } })),
    enabled: !!person,
    retry: false,
  });
}

function useRefresh(person: string | null | undefined, ticket?: number) {
  const qc = useQueryClient();
  return () => {
    void qc.invalidateQueries({ queryKey: ["ad-account", person] });
    void qc.invalidateQueries({ queryKey: ["directory-approvals"] });
    if (ticket) {
      void qc.invalidateQueries({ queryKey: ["ticket", ticket] });
      void qc.invalidateQueries({ queryKey: ["directory-ops", ticket] });
    }
  };
}

/** Основание, подтверждение и кнопка — общий низ обеих форм. */
function Confirm({ basis, setBasis, ready, pending, error, onSubmit, onClose }: { basis: string; setBasis: (v: string) => void; ready: boolean; pending: boolean; error: unknown; onSubmit: () => void; onClose: () => void }) {
  const { t } = useTranslation();
  const [sure, setSure] = useState(false);
  return (
    <>
      <Field label={t("directory.basis")}>
        <Input value={basis} maxLength={2000} onChange={(e) => setBasis(e.target.value)} />
      </Field>
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={sure} onChange={(e) => setSure(e.target.checked)} />
        {t("directory.sure")}
      </label>
      {error ? <ErrorBox error={error} /> : null}
      <div className="flex justify-end gap-2">
        <Button onClick={onClose}>{t("common.cancel")}</Button>
        <Button variant="primary" disabled={!sure || !basis.trim() || !ready || pending} onClick={onSubmit}>
          {t("directory.confirm")}
        </Button>
      </div>
    </>
  );
}

/** «Переместить»: учётка — в другую OU из разрешённых (из архивной — возврат). Имя (CN) не меняется. */
export function MoveDialog({ person, ticket, onClose }: { person: string; ticket?: number; onClose: () => void }) {
  const { t } = useTranslation();
  const q = useAccount(person);
  const refresh = useRefresh(person, ticket);
  const [key] = useState(newKey);
  const [ou, setOu] = useState("");
  const [basis, setBasis] = useState(ticket ? t("directory.basisDefault", { n: ticket }) : "");
  const a = q.data;
  const target = ou || a?.move_targets[0] || "";
  const move = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/operations", {
          body: { kind: "user.move", person_id: person, to_ou: target, basis: basis.trim(), ticket_number: ticket ?? null, idempotency_key: key, confirm: true },
        }),
      ),
    meta: { toast: t("directory.moveQueued") },
    onSuccess: () => {
      refresh();
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={t("directory.kind.move")}>
      <div className="space-y-3 text-sm">
        {q.isPending && <Spinner />}
        {q.error && <ErrorBox error={q.error} />}
        {a && (
          <>
            <div>
              <div className="font-mono text-xs">{a.login}</div>
              <div className="font-mono text-xs break-all text-muted">{a.dn}</div>
            </div>
            {a.move_targets.length > 0 ? (
              <Field label={t("directory.moveTo")}>
                <Select value={target} onChange={(e) => setOu(e.target.value)}>
                  {a.move_targets.map((o) => (
                    <option key={o} value={o}>
                      {o}
                    </option>
                  ))}
                </Select>
              </Field>
            ) : (
              <p className="text-xs text-muted">{t("directory.noMoveTargets")}</p>
            )}
            <p className="text-xs text-muted">{t("directory.moveHint")}</p>
            <Confirm basis={basis} setBasis={setBasis} ready={!!target} pending={move.isPending} error={move.error} onSubmit={() => move.mutate()} onClose={onClose} />
          </>
        )}
      </div>
    </Dialog>
  );
}

/** «Уволить»: дата и заявка для описания; выполняется после согласования вторым человеком. Из пункта чек-листа
 * «Уволить в AD» сотрудник выбирается здесь же (заявитель заявки — обычно не он). */
export function OffboardDialog({ person, ticket, onClose }: { person?: string | null; ticket?: { number: number; item?: string }; onClose: () => void }) {
  const { t } = useTranslation();
  const [picked, setPicked] = useState<Person | null>(null);
  const who = person ?? picked?.id ?? null;
  const q = useAccount(who);
  const refresh = useRefresh(who, ticket?.number);
  const [key] = useState(newKey);
  // Пусто — сегодня по часовому поясу Helpdesk (решает сервер, а не часы браузера).
  const [date, setDate] = useState("");
  const [number, setNumber] = useState(ticket ? String(ticket.number) : "");
  const [basis, setBasis] = useState(ticket ? t("directory.basisDefault", { n: ticket.number }) : "");
  const n = Number.parseInt(number, 10);
  const ticketNumber = Number.isFinite(n) && n > 0 ? n : null;
  const a = q.data;
  const offboard = useMutation({
    mutationFn: () =>
      ok<OperationView>(
        api.POST("/api/directory/operations", {
          body: {
            kind: "user.offboard",
            person_id: who,
            offboard_date: date || null,
            ticket_number: ticketNumber,
            checklist_item_id: ticket?.item ?? null,
            basis: basis.trim(),
            idempotency_key: key,
            confirm: true,
          },
        }),
      ),
    meta: { toast: t("directory.offboardSent") },
    onSuccess: () => {
      refresh();
      onClose();
    },
  });
  return (
    <Dialog open onClose={onClose} title={t("directory.kind.offboard")}>
      <div className="space-y-3 text-sm">
        {!person && (
          <Field label={t("directory.person")}>
            <PersonPicker value={picked} onPick={setPicked} />
          </Field>
        )}
        {who && q.isPending && <Spinner />}
        {q.error && <ErrorBox error={q.error} />}
        {a && (
          <div>
            <div className="font-mono text-xs">{a.login}</div>
            <div className="font-mono text-xs break-all text-muted">{a.dn}</div>
            {a.archived && <p className="mt-1 text-xs text-bad">{t("directory.archivedHint")}</p>}
          </div>
        )}
        <p className="text-xs text-muted">{t("directory.offboardHint")}</p>
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={t("directory.offboardDate")} hint={t("directory.offboardDateHint")}>
            <Input type="date" value={date} onChange={(e) => setDate(e.target.value)} />
          </Field>
          <Field label={t("directory.offboardTicket")} hint={t("directory.offboardTicketHint")}>
            <Input inputMode="numeric" value={number} disabled={!!ticket} onChange={(e) => setNumber(e.target.value.replace(/\D/g, ""))} />
          </Field>
        </div>
        <Confirm
          basis={basis}
          setBasis={setBasis}
          ready={!!who && !!a && a.can_offboard}
          pending={offboard.isPending}
          error={offboard.error}
          onSubmit={() => offboard.mutate()}
          onClose={onClose}
        />
      </div>
    </Dialog>
  );
}
