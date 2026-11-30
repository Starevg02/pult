// Состояние выдачи доступа: шаг робота, срок, отзыв, ошибка (общий для «Мои доступы» и карточки заявки).
import { useMutation } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { api, ok, type AccessRequestView } from "../../api/client";
import { formatDate } from "../../format";
import { can, useMe } from "../../session";
import { Badge, Button, ErrorBox } from "../../ui";
import { dyn } from "../helpdesk/helpdeskUtil";

/** «Есть на ПК сотрудника» по инвентаризации агента: да, нет, нет данных. */
function OnPc({ value, yes, no, unknown }: { value?: boolean | null; yes: string; no: string; unknown: string }) {
  return (
    <div className={`mt-1 text-xs ${value ? "text-ok" : "text-muted"}`}>{value == null ? unknown : value ? yes : no}</div>
  );
}

/** Выдача: шаг робота, срок, ошибка, есть ли на ПК сотрудника программа, принтер, ярлык папки. */
export function Delivery({ r }: { r: AccessRequestView }) {
  const { t, i18n } = useTranslation();
  // Проверка по ПК имеет смысл, когда доступ выдан или уже забран.
  const pcCheck = r.status === "done" || r.status === "revoked";
  return (
    <>
      {r.delivery && (
        <div className="mt-1">
          <Badge tone="accent">{dyn(t, `access.delivery.${r.delivery}`)}</Badge>
        </div>
      )}
      {r.expires_at && r.status !== "revoked" && (
        <div className="mt-1 text-xs text-muted">
          {t("access.until")}: {formatDate(r.expires_at, i18n.language)}
        </div>
      )}
      {r.revoked_at && (
        <div className="mt-1 text-xs text-muted">
          {t("access.revokedAt")}: {formatDate(r.revoked_at, i18n.language)}
          {r.revoke_reason && ` · ${dyn(t, `access.revokeReason.${r.revoke_reason}`)}`}
        </div>
      )}
      {r.resource_path && <div className="mt-1 font-mono text-xs text-muted">{r.resource_path}</div>}
      {r.program_installed != null && (
        <div className={`mt-1 text-xs ${r.program_installed ? "text-ok" : "text-muted"}`}>
          {r.program_installed ? t("access.programInstalled") : t("access.programMissing")}
        </div>
      )}
      {pcCheck && r.resource_kind === "printer" && (
        <OnPc value={r.printer_connected} yes={t("access.printerConnected")} no={t("access.printerMissing")} unknown={t("access.printerUnknown")} />
      )}
      {pcCheck && r.resource_kind === "share" && r.resource_path && (
        <OnPc value={r.shortcut_present} yes={t("access.shortcutPresent")} no={t("access.shortcutMissing")} unknown={t("access.shortcutUnknown")} />
      )}
      {r.error && <div className="mt-1 text-xs text-bad">{r.error}</div>}
    </>
  );
}

/** «Повторить» шаг с ошибкой (инженер, владелец ресурса, администратор ресурсов) и «Сбросить шаг»,
 *  если он завис (администратор ресурсов). */
export function StepActions({ r, engineer, onDone }: { r: AccessRequestView; engineer: boolean; onDone: () => void }) {
  const { t } = useTranslation();
  const me = useMe().data;
  const admin = can(me, "helpdesk.access.resources");
  const owner = !!me?.person_id && me.person_id === r.resource_owner_id;
  const retry = useMutation({
    meta: { toast: t("access.robotQueued") },
    mutationFn: () => ok(api.POST("/api/helpdesk/access/{id}/retry", { params: { path: { id: r.id } } })),
    onSuccess: onDone,
  });
  const reset = useMutation({
    mutationFn: () => ok(api.POST("/api/helpdesk/access/{id}/reset", { params: { path: { id: r.id } } })),
    onSuccess: onDone,
  });
  const canRetry = !!r.error && !r.delivery && ["approved", "done"].includes(r.status) && (engineer || owner || admin);
  const canReset = admin && (r.delivery === "granting" || r.delivery === "revoking");
  if (!canRetry && !canReset) return null;
  return (
    <span className="inline-flex flex-wrap gap-1">
      {canRetry && (
        <Button className="px-2 py-0.5 text-xs" disabled={retry.isPending} onClick={() => retry.mutate()}>
          {t("access.retry")}
        </Button>
      )}
      {canReset && (
        <Button className="px-2 py-0.5 text-xs" variant="danger" disabled={reset.isPending} title={t("access.resetHint")} onClick={() => reset.mutate()}>
          {t("access.reset")}
        </Button>
      )}
      {(retry.error || reset.error) && <ErrorBox error={retry.error ?? reset.error} />}
    </span>
  );
}
