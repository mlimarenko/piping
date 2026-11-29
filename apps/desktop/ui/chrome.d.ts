export function getInvoke(): ((command: string, args?: Record<string, unknown>) => Promise<unknown>) | undefined;
export function getLanguage(): "en" | "ru";
export function getSavedLanguage(): "en" | "ru" | null;
export function t(key: string): string;
export function initChrome(options?: { onLanguageChange?: (language: "en" | "ru") => void }): Promise<void>;
