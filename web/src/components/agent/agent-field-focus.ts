// @formal surface requirement=product.admin_console.console_workflows
// @formal reason: Field coordinates resolve only presentation targets, never configuration or validity.

/** Owner diagnostics use dotted paths; accept indexed and JSON-pointer
 * coordinates at this same navigation boundary, without evaluating selectors. */
export function configurationFieldPath(path: string): string {
  return path.startsWith("/")
    ? path.slice(1).split("/").map((part) => part.replaceAll("~1", "/").replaceAll("~0", "~")).join(".")
    : path.replace(/\[(\d+)\]/g, ".$1");
}

/** Markers belong to the product's authored controls, not shared UI internals.
 * Prefer the most specific visible field/group; a group's invalid input takes
 * precedence over its unrelated first control. Unknown paths use Source. */
export function configurationFieldTarget(root: HTMLElement, path: string): HTMLElement | undefined {
  const normalized = configurationFieldPath(path);
  const anchors = [...root.querySelectorAll<HTMLElement>("[data-config-path]")]
    .filter((element) => {
      const field = element.dataset.configPath!;
      return normalized === field || normalized.startsWith(`${field}.`);
    }).sort((a, b) => b.dataset.configPath!.length - a.dataset.configPath!.length
      || (a.contains(b) ? 1 : b.contains(a) ? -1 : 0));
  for (const anchor of anchors) {
    if (anchor.closest("[hidden]")) continue;
    return anchor.querySelector<HTMLElement>('input[aria-invalid="true"], textarea[aria-invalid="true"], select[aria-invalid="true"]') ?? anchor;
  }
}
