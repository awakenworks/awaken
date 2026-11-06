// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Locale selection and message translation are console presentation infrastructure.
import { createI18n } from "@awaken/ui/i18n/react";

import type EnglishMessages from "./locales/en";
import enBootstrap from "./locales/en/bootstrap.json" with { type: "json" };
import zhBootstrap from "./locales/zh/bootstrap.json" with { type: "json" };
import jaBootstrap from "./locales/ja/bootstrap.json" with { type: "json" };
import arBootstrap from "./locales/ar/bootstrap.json" with { type: "json" };

export type AgentsLocale = "en" | "zh" | "ja" | "ar";

type AgentsMessageKey = keyof typeof EnglishMessages | "language.error"
  | "Language" | "Search…" | "Switch language"
  | "Appearance" | "System" | "Light" | "Dark"
  | "Workspace" | "Awaken products" | "Current product and Workspace"
  | "Plan work and coordinate outcomes" | "Usage & Billing" | "Cloud settings";

const catalogs = { en: enBootstrap, zh: zhBootstrap, ja: jaBootstrap, ar: arBootstrap };

export const AGENTS_LOCALES = [
    { id: "en", htmlLang: "en-US", label: "English" },
    { id: "zh", htmlLang: "zh-Hans", label: "简体中文", fallback: "en" },
    { id: "ja", label: "日本語", fallback: "en" },
    { id: "ar", label: "العربية", direction: "rtl", fallback: "en" },
] as const;

const agentsI18n = createI18n<AgentsLocale, AgentsMessageKey>({
  locales: AGENTS_LOCALES,
  loadCatalog: async (locale) => {
    if (locale === "en") return {};
    const loaders = { zh: () => import("./locales/zh"), "zh-Hans": () => import("./locales/zh"), ja: () => import("./locales/ja"), ar: () => import("./locales/ar") };
    return (await loaders[locale]()).default;
  },
  defaultLocale: "en",
  storageKey: "awaken.console.locale",
  catalogs,
});

export const AgentsI18nProvider = agentsI18n.I18nProvider;
export const useAgentsI18n = agentsI18n.useI18n;

export function LanguageSelect() {
  const { t } = useAgentsI18n();
  return <agentsI18n.LanguageSelect label={t("Language")} errorLabel={t("language.error")} />;
}

export const text = (message: string, options?: Parameters<typeof agentsI18n.text>[1]) =>
  agentsI18n.text(message as AgentsMessageKey, options);
export const textForLocale = (locale: AgentsLocale, message: string, options?: Parameters<typeof agentsI18n.text>[1]) =>
  agentsI18n.textForLocale(locale, message as AgentsMessageKey, options);
export const useTranslationUpdates = agentsI18n.useTranslationUpdates;
export const RichText = agentsI18n.RichText;

export const formattingLocale = agentsI18n.getFormattingLocale;
