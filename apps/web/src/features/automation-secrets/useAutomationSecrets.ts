import { useQuery } from "@tanstack/react-query";
import {
  AUTOMATION_SECRETS_QUERY_KEY,
  listAutomationSecrets,
  type AutomationSecret,
} from "@/features/automation-secrets/api";

export interface AutomationSecretsState {
  items: AutomationSecret[];
  isPending: boolean;
  isError: boolean;
}

export function useAutomationSecrets(enabled = true): AutomationSecretsState {
  const query = useQuery({
    queryKey: AUTOMATION_SECRETS_QUERY_KEY,
    queryFn: listAutomationSecrets,
    staleTime: 30_000,
    enabled,
  });
  return {
    items: query.isError ? [] : query.data ?? [],
    isPending: query.data === undefined && query.isPending,
    isError: query.isError,
  };
}
