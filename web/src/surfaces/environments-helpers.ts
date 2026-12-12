import { textForLocale } from "../i18n";
import { DEFAULT_ENVIRONMENT_ID } from "../lib/api/client";
import type {
  Environment,
  EnvironmentConfig,
  EnvironmentPackages,
  SandboxExecutionPolicy,
  SandboxProvisioning,
} from "../lib/api/types";

export const PACKAGE_MANAGERS = ["apt", "cargo", "gem", "go", "npm", "pip"] as const;
export type PackageManager = typeof PACKAGE_MANAGERS[number];
export type PackageDraft = Record<PackageManager, string>;
export type EnvironmentUpdateConfig =
  | EnvironmentConfig
  | (Omit<EnvironmentConfig, "packages"> & { packages: null });

export const emptyPackages = (): PackageDraft => ({
  apt: "",
  cargo: "",
  gem: "",
  go: "",
  npm: "",
  pip: "",
});

export function parsePackageList(value: string): string[] {
  return value.split(/[\n,]/).map((item) => item.trim()).filter(Boolean);
}

export function packageDraft(packages?: EnvironmentPackages): PackageDraft {
  return Object.fromEntries(
    PACKAGE_MANAGERS.map((manager) => [manager, packages?.[manager]?.join("\n") ?? ""]),
  ) as PackageDraft;
}

export function hasPackageRequirements(packages: PackageDraft): boolean {
  return PACKAGE_MANAGERS.some((manager) => parsePackageList(packages[manager]).length > 0);
}

export function resolveEnvironmentProvisioning(
  placement: "cloud" | "self_hosted",
  provisioning: SandboxProvisioning,
): SandboxProvisioning {
  return placement === "self_hosted" ? provisioning : "eager";
}

export function normalizeEnvironmentName(name: string, fallback = "environment"): string {
  return name.trim() || fallback;
}

export function canMutateEnvironment(
  environment: Pick<Environment, "id" | "archived_at">,
): boolean {
  return !environment.archived_at;
}

export function canArchiveEnvironment(
  environment: Pick<Environment, "id" | "archived_at">,
  defaultEnvironmentId: string = DEFAULT_ENVIRONMENT_ID,
): boolean {
  return !environment.archived_at && environment.id !== defaultEnvironmentId;
}

export function assertSandboxProvisioningPlacement(
  placement: "cloud" | "self_hosted",
  provisioning: SandboxProvisioning,
): void {
  if (provisioning === "on_tool_use" && placement !== "self_hosted") {
    throw new Error("on_tool_use Sandbox provisioning requires a self-hosted native Awaken Environment");
  }
}

export function buildDeferredSandboxPolicy(
  environmentId: string,
  placement: "cloud" | "self_hosted",
  provisioning: SandboxProvisioning,
): Pick<SandboxExecutionPolicy, "id" | "config" | "provisioning" | "disabled"> | null {
  if (provisioning !== "on_tool_use") return null;
  assertSandboxProvisioningPlacement(placement, provisioning);
  return {
    id: `environment-${environmentId}-sandbox`,
    config: {},
    provisioning: "on_tool_use",
    disabled: false,
  };
}

export function isolationLabel(config: EnvironmentConfig): string {
  return config.networking?.type ?? "provider default";
}

export function networkingLabel(
  config: EnvironmentConfig,
  locale: import("../i18n").AgentsLocale = "en",
): string {
  const value = isolationLabel(config);
  return textForLocale(
    locale,
    value === "provider default" ? "Provider default" : value === "unrestricted" ? "Unrestricted" : "Allowlist",
  );
}

export function buildEnvironmentConfig(
  placement: "cloud" | "self_hosted",
  networking: "unrestricted" | "limited",
  hosts: string,
  packages: PackageDraft = emptyPackages(),
  allowMcpServers = true,
  allowPackageManagers = true,
): EnvironmentConfig {
  if (placement === "self_hosted") return { type: "self_hosted" };
  const config: EnvironmentConfig = {
    type: "cloud",
    networking: networking === "limited"
      ? {
          type: "limited",
          allowed_hosts: hosts.split(",").map((host) => host.trim()).filter(Boolean),
          allow_mcp_servers: allowMcpServers,
          allow_package_managers: allowPackageManagers,
        }
      : { type: "unrestricted" },
  };
  if (hasPackageRequirements(packages)) {
    config.packages = {
      type: "packages",
      ...Object.fromEntries(PACKAGE_MANAGERS.map((manager) => [manager, parsePackageList(packages[manager])])),
    };
  }
  return config;
}

/** Updates must send an explicit null when the user clears every package field.
 * Omitting the field means "preserve the previous package requirements" in the
 * Managed Agents PATCH contract. */
export function buildEnvironmentUpdateConfig(
  placement: "cloud" | "self_hosted",
  networking: "unrestricted" | "limited",
  hosts: string,
  packages: PackageDraft = emptyPackages(),
  allowMcpServers = true,
  allowPackageManagers = true,
): EnvironmentUpdateConfig {
  const config = buildEnvironmentConfig(placement, networking, hosts, packages, allowMcpServers, allowPackageManagers);
  if (placement === "cloud" && !hasPackageRequirements(packages)) return { ...config, packages: null };
  return config;
}
