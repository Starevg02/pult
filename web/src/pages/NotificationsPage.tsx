// Уведомления в портале: список и «прочитано».
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useTranslation } from "react-i18next";
import { api, ok, type NotificationList } from "../api/client";
import { Button, Card, Empty, ErrorBox, PageHeader, Spinner } from "../ui";
import { formatDate } from "../format";
import { dyn } from "./helpdesk/helpdeskUtil";
import { TicketLink } from "./helpdesk/parts";

// Подпись вида — из словаря `notifications.kind.*`; неизвестный вид — «Уведомление».
// Что у каждого вида сервера есть подпись, проверяет тест `crates/pult-helpdesk/tests/ui_labels.rs`.
type TicketPayload = { number?: number; title?: string; error?: unknown };
// Оповещение мониторинга: источник, название, узел.
type AlertPayload = { source?: string; title?: string; host?: string | null };
// Коммуникации: чат и его название.
type ChatPayload = { chat?: string; title?: string | null };
// Стена профиля: чья стена и текст записи.
type WallPayload = { wall?: string; title?: string };
// Уведомление с текстом (отчёт об увольнении руководителю): заголовок и многострочный текст.
type TextPayload = { title?: string; text?: string };
// Сводные уведомления: сколько нового и где смотреть.
type CountPayload = { count?: number };
const COUNT_LINK = {
  "helpdesk.ad_events": "/admin/ad-triggers",
  "helpdesk.ad_events_held": "/admin/ad-triggers",
  "helpdesk.hr_review": "/admin/hr-events",
  "helpdesk.hr_held": "/admin/hr-events",
  "helpdesk.hr_late": "/admin/hr-events",
  "helpdesk.hr_waiting": "/admin/hr-events",
  "helpdesk.hr_key_owner": "/admin/hr-events",
  "helpdesk.access_reconcile": "/access/reconciliation",
} as const;
const countLink = (kind: string) => (kind in COUNT_LINK ? COUNT_LINK[kind as keyof typeof COUNT_LINK] : null);

export function NotificationsPage() {
  const { t, i18n } = useTranslation();
  const qc = useQueryClient();
  const kindLabel = (k: string) => (i18n.exists(`notifications.kind.${k}`) ? dyn(t, `notifications.kind.${k}`) : t("notifications.kind.other"));
  const q = useQuery({ queryKey: ["notifications"], queryFn: () => ok<NotificationList>(api.GET("/api/notifications")) });
  const read = useMutation({
    mutationFn: (ids: string[]) => ok(api.POST("/api/notifications/read", { body: { ids } })),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["notifications"] }),
  });
  return (
    <div className="mx-auto max-w-3xl">
      <PageHeader title={t("notifications.title")}>
        {(q.data?.unread ?? 0) > 0 && <Button onClick={() => read.mutate([])}>{t("notifications.readAll")}</Button>}
      </PageHeader>
      {q.error ? (
        <ErrorBox error={q.error} onRetry={() => void q.refetch()} />
      ) : q.isPending ? (
        <Spinner />
      ) : q.data.items.length === 0 ? (
        <Empty>{t("notifications.empty")}</Empty>
      ) : (
        <Card>
          <ul className="divide-y divide-line">
            {q.data.items.map((n) => {
              // Переход по уведомлению — значит, его прочитали.
              const opened = n.read_at ? undefined : () => read.mutate([n.id]);
              const list = countLink(n.kind);
              return (
              <li key={n.id} className="flex items-start gap-3 px-4 py-3 text-sm">
                {!n.read_at && <span className="mt-1.5 h-2 w-2 shrink-0 rounded-full bg-accent" aria-label={t("notifications.unread")} />}
                <div className="min-w-0 flex-1">
                  <div className={n.read_at ? "" : "font-semibold"}>{kindLabel(n.kind)}</div>
                  {typeof (n.payload as unknown as TicketPayload).number === "number" ? (
                    <TicketLink number={(n.payload as unknown as Required<TicketPayload>).number} className="truncate text-xs text-accent" onClick={opened}>
                      #{(n.payload as unknown as TicketPayload).number} {(n.payload as unknown as TicketPayload).title}
                    </TicketLink>
                  ) : list ? (
                    <Link to={list} className="block truncate text-xs text-accent" onClick={opened}>
                      {t("notifications.count", { n: (n.payload as unknown as CountPayload).count ?? 0 })}
                    </Link>
                  ) : typeof (n.payload as unknown as ChatPayload).chat === "string" ? (
                    <Link to="/chats/$id" params={{ id: String((n.payload as unknown as ChatPayload).chat) }} className="block truncate text-xs text-accent" onClick={opened}>
                      {(n.payload as unknown as ChatPayload).title ?? ""}
                    </Link>
                  ) : typeof (n.payload as unknown as WallPayload).wall === "string" ? (
                    <Link to="/people/$id" params={{ id: String((n.payload as unknown as WallPayload).wall) }} className="block truncate text-xs text-accent" onClick={opened}>
                      {(n.payload as unknown as WallPayload).title ?? ""}
                    </Link>
                  ) : typeof (n.payload as unknown as TextPayload).text === "string" ? (
                    <div className="text-xs text-muted">
                      <div className="truncate">{(n.payload as unknown as TextPayload).title ?? ""}</div>
                      <div className="mt-1 whitespace-pre-wrap break-words">{(n.payload as unknown as TextPayload).text}</div>
                    </div>
                  ) : typeof (n.payload as unknown as AlertPayload).title === "string" ? (
                    <div className="truncate text-xs text-muted">
                      {[(n.payload as unknown as AlertPayload).source, (n.payload as unknown as AlertPayload).title, (n.payload as unknown as AlertPayload).host].filter(Boolean).join(" · ")}
                    </div>
                  ) : (
                    <div className="truncate text-xs text-muted">{typeof (n.payload as unknown as TicketPayload).error === "string" ? String((n.payload as unknown as TicketPayload).error) : JSON.stringify(n.payload)}</div>
                  )}
                </div>
                <span className="shrink-0 text-xs text-muted">{formatDate(n.created_at, i18n.language)}</span>
                {!n.read_at && (
                  <Button variant="ghost" onClick={() => read.mutate([n.id])}>
                    {t("notifications.markRead")}
                  </Button>
                )}
              </li>
              );
            })}
          </ul>
        </Card>
      )}
    </div>
  );
}
