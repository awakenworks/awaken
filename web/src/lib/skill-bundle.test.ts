import { describe, expect, it } from "vitest";
import { encoder, skillFilesFromTar, skillRuntimeFromTar } from "./skill-bundle";

function buildStoredZip(
  entries: ReadonlyArray<{
    readonly path: string;
    readonly bytes: Uint8Array;
    readonly unixMode?: number;
    readonly method?: number;
  }>,
): Uint8Array {
  const localParts: Uint8Array[] = [];
  const centralParts: Uint8Array[] = [];
  let offset = 0;

  for (const entry of entries) {
    const nameBytes = encoder.encode(entry.path);
    const method = entry.method ?? 0;
    const mode = entry.unixMode ?? 0o100644;

    const local = new Uint8Array(30 + nameBytes.length + entry.bytes.length);
    const lv = new DataView(local.buffer);
    lv.setUint32(0, 0x04034b50, true);
    lv.setUint16(4, 20, true);
    lv.setUint16(8, method, true);
    lv.setUint32(18, entry.bytes.length, true);
    lv.setUint32(22, entry.bytes.length, true);
    lv.setUint16(26, nameBytes.length, true);
    local.set(nameBytes, 30);
    local.set(entry.bytes, 30 + nameBytes.length);
    localParts.push(local);

    const central = new Uint8Array(46 + nameBytes.length);
    const cv = new DataView(central.buffer);
    cv.setUint32(0, 0x02014b50, true);
    cv.setUint16(4, (3 << 8) | 20, true); // Unix creator
    cv.setUint16(6, 20, true);
    cv.setUint16(10, method, true);
    cv.setUint32(20, entry.bytes.length, true);
    cv.setUint32(24, entry.bytes.length, true);
    cv.setUint16(28, nameBytes.length, true);
    cv.setUint32(38, (mode & 0xffff) << 16, true);
    cv.setUint32(42, offset, true);
    central.set(nameBytes, 46);
    centralParts.push(central);

    offset += local.length;
  }

  const cdOffset = offset;
  const cdSize = centralParts.reduce((sum, part) => sum + part.length, 0);
  const eocd = new Uint8Array(22);
  const ev = new DataView(eocd.buffer);
  ev.setUint32(0, 0x06054b50, true);
  ev.setUint16(8, entries.length, true);
  ev.setUint16(10, entries.length, true);
  ev.setUint32(12, cdSize, true);
  ev.setUint32(16, cdOffset, true);

  const total = cdOffset + cdSize + eocd.length;
  const out = new Uint8Array(total);
  let cursor = 0;
  for (const part of [...localParts, ...centralParts, eocd]) {
    out.set(part, cursor);
    cursor += part.length;
  }
  return out;
}

function buildTar(
  entries: ReadonlyArray<{ readonly path: string; readonly bytes: Uint8Array; readonly mode?: number }>,
): Uint8Array {
  const chunks: Uint8Array[] = [];
  for (const entry of entries) {
    const header = new Uint8Array(512);
    header.set(encoder.encode(entry.path), 0);
    header.set(encoder.encode((entry.mode ?? 0o644).toString(8).padStart(7, "0")), 100);
    header.set(encoder.encode(entry.bytes.length.toString(8).padStart(11, "0")), 124);
    header[156] = 48; // '0' regular file
    chunks.push(header);
    const padded = new Uint8Array(Math.ceil(entry.bytes.length / 512) * 512);
    padded.set(entry.bytes, 0);
    chunks.push(padded);
  }
  chunks.push(new Uint8Array(1024));
  const total = chunks.reduce((sum, part) => sum + part.length, 0);
  const out = new Uint8Array(total);
  let cursor = 0;
  for (const chunk of chunks) {
    out.set(chunk, cursor);
    cursor += chunk.length;
  }
  return out;
}

describe("skillFilesFromTar (stored ZIP and legacy POSIX TAR)", () => {
  it("extracts files, binary bytes, and POSIX executable bits from stored ZIP archives", () => {
    const skillMd = encoder.encode("---\nname: demo\n---\nRun helper.");
    const helperBin = new Uint8Array([0x7f, 0x45, 0x4c, 0x46, 0x00, 0x01]);
    const zip = buildStoredZip([
      { path: "demo-skill/", bytes: new Uint8Array(0), unixMode: 0o040755 },
      { path: "demo-skill/SKILL.md", bytes: skillMd, unixMode: 0o100644 },
      { path: "demo-skill/scripts/helper.bin", bytes: helperBin, unixMode: 0o100755 },
    ]);

    const files = skillFilesFromTar(zip);
    expect(files.map((f) => ({ path: f.path, executable: f.executable, len: f.bytes.length }))).toEqual([
      { path: "SKILL.md", executable: false, len: skillMd.length },
      { path: "scripts/helper.bin", executable: true, len: helperBin.length },
    ]);
    expect(Array.from(files[1]!.bytes)).toEqual(Array.from(helperBin));
    expect(skillRuntimeFromTar(zip)).toBe(true);
  });

  it("still parses legacy POSIX TAR archives and respects SKILL.md-only prompt runtime", () => {
    const skillMd = encoder.encode("---\nname: prompt-only\n---\nAnswer concisely.");
    const tar = buildTar([{ path: "prompt-only/SKILL.md", bytes: skillMd, mode: 0o644 }]);
    const files = skillFilesFromTar(tar);
    expect(files).toHaveLength(1);
    expect(files[0]?.path).toBe("SKILL.md");
    expect(files[0]?.executable).toBe(false);
    expect(skillRuntimeFromTar(tar)).toBe(false);
  });

  it("fails closed on corrupt ZIPs, unsupported compression methods, and archives lacking SKILL.md", () => {
    const missingSkillZip = buildStoredZip([
      { path: "pkg/README.md", bytes: encoder.encode("no skill") },
    ]);
    expect(() => skillFilesFromTar(missingSkillZip)).toThrow(/no SKILL\.md/);

    const deflateZip = buildStoredZip([
      { path: "pkg/SKILL.md", bytes: encoder.encode("compressed"), method: 8 },
    ]);
    expect(() => skillFilesFromTar(deflateZip)).toThrow(/Invalid Skill content archive/);

    const truncatedZip = new Uint8Array([0x50, 0x4b, 0x03, 0x04, 0x14, 0x00]);
    expect(() => skillFilesFromTar(truncatedZip)).toThrow(/Invalid Skill content archive/);
  });
});
