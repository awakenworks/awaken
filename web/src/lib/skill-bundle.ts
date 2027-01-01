// @formal surface requirement=resource.skills.version_pinning
// @formal reason: Browser-only bundle viewing and version coordinates; Resources owns content admission.
import type { MultipartFile } from "./api/client";

export interface DraftFile {
  path: string;
  bytes: Uint8Array;
  executable: boolean;
}

export const encoder = new TextEncoder();
export const decoder = new TextDecoder();
/** Skill ordinals are opaque decimal u64 strings on the beta wire. Never round
 * an unsafe numeric value or substitute `latest` while reading a frozen bundle. */
export function exactSkillVersion(value: unknown): string {
  if (typeof value === "number" && !Number.isSafeInteger(value)) throw new Error("Choose an exact Skill version.");
  const version = typeof value === "string" || typeof value === "number" ? String(value) : "";
  if (!/^[1-9]\d{0,19}$/.test(version) || BigInt(version) > 18_446_744_073_709_551_615n) throw new Error("Choose an exact Skill version.");
  return version;
}

export function sameBytes(left: Uint8Array, right: Uint8Array): boolean {
  return left.length === right.length && left.every((value, index) => value === right[index]);
}

export function textFile(file: DraftFile): boolean {
  if (file.bytes.includes(0)) return false;
  const extension = file.path.split(".").pop()?.toLowerCase();
  if (["md", "txt", "json", "yaml", "yml", "toml", "sh", "py", "js", "ts", "tsx", "jsx", "rs", "go", "xml", "csv"].includes(extension ?? "")) return true;
  try {
    new TextDecoder("utf-8", { fatal: true }).decode(file.bytes);
    return true;
  } catch {
    return false;
  }
}

export function multipart(files: readonly DraftFile[]): MultipartFile[] {
  return files.map((file) => ({ path: file.path, blob: new Blob([file.bytes as BlobPart]) }));
}

export function skillNeedsSandbox(paths: readonly string[], skillMd: string): boolean {
  const supportFiles = paths.filter((path) => !path.endsWith("SKILL.md"));
  if (supportFiles.length > 0) return true;
  const frontmatter = skillMd.match(/^---\s*\n([\s\S]*?)\n---(?:\s*\n|$)/)?.[1] ?? "";
  return /^environment\s*:\s*(filesystem|hand)\s*$/im.test(frontmatter);
}

function tarText(bytes: Uint8Array, start: number, length: number): string {
  const end = bytes.indexOf(0, start);
  return decoder.decode(bytes.subarray(start, end >= start && end < start + length ? end : start + length)).trim();
}

function isZipArchive(archive: Uint8Array): boolean {
  return (
    archive.length >= 4
    && archive[0] === 0x50
    && archive[1] === 0x4b
    && (
      (archive[2] === 0x03 && archive[3] === 0x04)
      || (archive[2] === 0x05 && archive[3] === 0x06)
    )
  );
}

function skillFilesFromZip(archive: Uint8Array): DraftFile[] {
  const view = new DataView(archive.buffer, archive.byteOffset, archive.byteLength);
  const minEocdOffset = Math.max(0, archive.length - 22 - 0xffff);
  let eocdOffset = -1;
  for (let offset = archive.length - 22; offset >= minEocdOffset; offset -= 1) {
    if (view.getUint32(offset, true) === 0x06054b50) {
      eocdOffset = offset;
      break;
    }
  }
  if (eocdOffset < 0) {
    throw new Error("Invalid Skill content archive");
  }
  const entryCount = view.getUint16(eocdOffset + 10, true);
  const cdSize = view.getUint32(eocdOffset + 12, true);
  const cdOffset = view.getUint32(eocdOffset + 16, true);
  if (cdOffset + cdSize > eocdOffset) {
    throw new Error("Invalid Skill content archive");
  }

  const files: DraftFile[] = [];
  let pos = cdOffset;
  for (let index = 0; index < entryCount; index += 1) {
    if (pos + 46 > cdOffset + cdSize || view.getUint32(pos, true) !== 0x02014b50) {
      throw new Error("Invalid Skill content archive");
    }
    const method = view.getUint16(pos + 10, true);
    const compressedSize = view.getUint32(pos + 20, true);
    const uncompressedSize = view.getUint32(pos + 24, true);
    const nameLen = view.getUint16(pos + 28, true);
    const extraLen = view.getUint16(pos + 30, true);
    const commentLen = view.getUint16(pos + 32, true);
    const externalAttrs = view.getUint32(pos + 38, true);
    const localOffset = view.getUint32(pos + 42, true);
    if (pos + 46 + nameLen + extraLen + commentLen > cdOffset + cdSize) {
      throw new Error("Invalid Skill content archive");
    }
    const fullPath = decoder.decode(archive.subarray(pos + 46, pos + 46 + nameLen));
    pos += 46 + nameLen + extraLen + commentLen;
    if (fullPath.endsWith("/")) continue;
    if (method !== 0 || compressedSize !== uncompressedSize) {
      throw new Error("Invalid Skill content archive");
    }
    if (localOffset + 30 > archive.length || view.getUint32(localOffset, true) !== 0x04034b50) {
      throw new Error("Invalid Skill content archive");
    }
    const localNameLen = view.getUint16(localOffset + 26, true);
    const localExtraLen = view.getUint16(localOffset + 28, true);
    const dataStart = localOffset + 30 + localNameLen + localExtraLen;
    if (dataStart + uncompressedSize > archive.length) {
      throw new Error("Invalid Skill content archive");
    }
    const path = fullPath.split("/").slice(1).join("/") || fullPath;
    const unixMode = (externalAttrs >>> 16) & 0xffff;
    files.push({
      path,
      bytes: archive.slice(dataStart, dataStart + uncompressedSize),
      executable: (unixMode & 0o111) !== 0,
    });
  }
  if (!files.some((file) => file.path.endsWith("SKILL.md"))) {
    throw new Error("Skill content archive has no SKILL.md");
  }
  return files;
}

/** Inspect the official beta Skill content archive (stored ZIP or legacy POSIX TAR)
 * without depending on non-standard fields in the version metadata response. */
export function skillFilesFromTar(archive: Uint8Array): DraftFile[] {
  if (isZipArchive(archive)) {
    return skillFilesFromZip(archive);
  }
  const files: DraftFile[] = [];
  for (let offset = 0; offset + 512 <= archive.length;) {
    const header = archive.subarray(offset, offset + 512);
    if (header.every((byte) => byte === 0)) break;
    const name = tarText(header, 0, 100);
    const prefix = tarText(header, 345, 155);
    const rawSize = tarText(header, 124, 12);
    const size = Number.parseInt(rawSize || "0", 8);
    const mode = Number.parseInt(tarText(header, 100, 8) || "0", 8);
    if (!Number.isSafeInteger(size) || size < 0 || offset + 512 + size > archive.length) {
      throw new Error("Invalid Skill content archive");
    }
    const fullPath = prefix ? `${prefix}/${name}` : name;
    const path = fullPath.split("/").slice(1).join("/") || fullPath;
    const kind = header[156];
    if (kind === 0 || kind === 48) {
      files.push({
        path,
        bytes: archive.slice(offset + 512, offset + 512 + size),
        executable: Number.isSafeInteger(mode) && (mode & 0o111) !== 0,
      });
    }
    offset += 512 + Math.ceil(size / 512) * 512;
  }
  if (!files.some((file) => file.path.endsWith("SKILL.md"))) {
    throw new Error("Skill content archive has no SKILL.md");
  }
  return files;
}

export function skillRuntimeFromTar(archive: Uint8Array): boolean {
  const files = skillFilesFromTar(archive);
  const skillMd = files.find((file) => file.path.endsWith("SKILL.md"));
  if (!skillMd) throw new Error("Skill content archive has no SKILL.md");
  return skillNeedsSandbox(files.map((file) => file.path), decoder.decode(skillMd.bytes));
}
