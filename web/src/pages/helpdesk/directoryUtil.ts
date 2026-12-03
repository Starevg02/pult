// Каталог AD: коды операций, ключи переводов, нужные разрешения, тона состояний.
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api, ok, type NewGroupInput, type OperationKind, type OperationView } from "../../api/client";
import { can, useMe, useModule } from "../../session";
import type { Tone } from "./helpdeskUtil";

/** Код операции → ключ перевода (точка в ключе i18next — разделитель). */
export const KIND_KEY: Record<string, string> = {
  "group.add_member": "addMember",
  "group.remove_member": "removeMember",
  "user.unlock": "unlock",
  "user.enable": "enable",
  "user.disable": "disable",
  "user.reset_password": "resetPassword",
  "user.update": "update",
  "user.set_flags": "setFlags",
  "user.create": "create",
  "group.create": "groupCreate",
  "group.update": "groupUpdate",
  "group.delete": "groupDelete",
  "user.move": "move",
  "user.offboard": "offboard",
  "user.reinstate": "reinstate",
};

export const KIND_PERM: Record<OperationKind, string> = {
  "group.add_member": "directory.group.add_member",
  "group.remove_member": "directory.group.remove_member",
  "user.unlock": "directory.user.unlock",
  "user.enable": "directory.user.enable",
  "user.disable": "directory.user.enable",
  "user.reset_password": "directory.user.reset_password",
  "user.update": "directory.user.edit",
  "user.set_flags": "directory.user.flags",
  "user.create": "directory.user.create",
  "group.create": "directory.group.manage",
  "group.update": "directory.group.manage",
  "group.delete": "directory.group.manage",
  "user.move": "directory.user.move",
  "user.offboard": "directory.user.offboard",
  "user.reinstate": "directory.user.restore",
};

/** Группа по DN — для показа: первое CN (`CN=Бухгалтерия,OU=…` → «Бухгалтерия»). */
export function groupName(dn: string): string {
  const m = /^\s*CN=((?:\\.|[^,])*)/i.exec(dn);
  return m?.[1] ? m[1].replace(/\\(.)/g, "$1") : dn;
}

export const accessTone: Record<string, Tone> = { new: "muted", pending: "accent", approved: "ok", rejected: "bad", done: "ok", revoked: "muted" };

/** Дата из поля `type="date"` — конец дня по местному времени, в ISO; пусто — без срока. */
export function untilIso(day: string): string | null {
  return day ? new Date(`${day}T23:59:00`).toISOString() : null;
}

/** `YYYY-MM-DD` по местному времени (для поля `type="date"`). */
function ymd(d: Date): string {
  const p = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}`;
}

/** Срок из ISO — местная дата для поля `type="date"` (не UTC: в UTC конец дня может уйти на соседнюю дату). */
export function localDay(iso: string): string {
  return ymd(new Date(iso));
}

/** Сегодня по местному времени — `min` для поля срока. */
export function todayLocal(): string {
  return ymd(new Date());
}

/** «Повторить» неудавшееся создание: продолжит с места остановки. */
export function useRetry(id: string, number?: number) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: () => ok<OperationView>(api.POST("/api/directory/operations/{id}/retry", { params: { path: { id } } })),
    onSettled: () => {
      void qc.invalidateQueries({ queryKey: ["directory-op", id] });
      if (number) void qc.invalidateQueries({ queryKey: ["directory-ops", number] });
    },
  });
}

/** Пустая форма новой группы AD. */
export const emptyGroup: NewGroupInput = { ou: "", name: "", sam: "", category: "security", scope: "global", description: "", managed_by: "" };

/** Символы, недопустимые в sAMAccountName группы. */
const SAM_FORBIDDEN = /["/\\[\]:;|=,+*?<>@]/;

/** sAMAccountName не указан, а имя для него не годится (запрещённые символы, точка в конце): нужно указать явно. */
export function samNeeded(v: NewGroupInput): boolean {
  const name = v.name.trim();
  return !(v.sam ?? "").trim() && name !== "" && (SAM_FORBIDDEN.test(name) || name.endsWith("."));
}

/** Отчёт «Изменения AD» доступен: модуль включён, есть право на отчёт или на управление каталогом. */
export function useAdReportAllowed(): boolean {
  const me = useMe().data;
  const on = useModule("directory");
  return on && (can(me, "directory.report") || can(me, "directory.manage"));
}
