import { formatDateValue } from "@awaken/ui/i18n";
import type { Locale } from "./app-state";

export function localeTag(locale: Locale): string {
  return { en: "en-US", zh: "zh-Hans", ja: "ja", ar: "ar" }[locale];
}

export function formatNumber(value: number, locale: Locale): string {
  return new Intl.NumberFormat(localeTag(locale)).format(value);
}

export function formatDateTime(value: Date | string | number | null | undefined, locale: Locale): string {
  return formatDateValue(localeTag(locale), value, {
    year: "numeric",
    month: "short",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export function formatTime(value: Date | string | number | null | undefined, locale: Locale): string {
  return formatDateValue(localeTag(locale), value, {
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}
