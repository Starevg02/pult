// Сценарии робота (ADR-0008, Р2): общие константы и запросы — отдельно от компонентов.
import { useQuery } from "@tanstack/react-query";
import { api, ok, type ScenarioApproval } from "../../api/client";
import { dyn } from "./helpdeskUtil";

export const SCENARIO_RUN = "helpdesk.scenario.run";
export const SCENARIO_MANAGE = "helpdesk.scenario.manage";

/** Ключ перевода вида шага: `ad.create_user` → `scenario.kind.ad_create_user`. */
export const kindLabel = (t: Parameters<typeof dyn>[0], kind: string) => dyn(t, `scenario.kind.${kind.replace(".", "_")}`);

/** Шаги сценариев, которые ждут моего решения: руководителю, владельцу ресурса, второму инженеру. */
export function useScenarioApprovals(enabled = true) {
  return useQuery({ queryKey: ["scenario-approvals"], queryFn: () => ok<ScenarioApproval[]>(api.GET("/api/helpdesk/scenario-approvals")), enabled, refetchInterval: 120_000 });
}
