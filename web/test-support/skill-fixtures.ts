// Shared inert Skill content fixtures; no product or storage authority.
export function skillTarFixture(entries: Array<[string, string, number?]>): Uint8Array {
  const encoder = new TextEncoder();
  const chunks = entries.map(([path, content, mode = 0o644]) => {
    const body = encoder.encode(content);
    const chunk = new Uint8Array(512 + Math.ceil(body.length / 512) * 512);
    chunk.set(encoder.encode(path), 0);
    chunk.set(encoder.encode(`${mode.toString(8).padStart(7, "0")}\0`), 100);
    chunk.set(encoder.encode(`${body.length.toString(8).padStart(11, "0")}\0`), 124);
    chunk[156] = "0".charCodeAt(0);
    chunk.set(body, 512);
    return chunk;
  });
  const size = chunks.reduce((total, chunk) => total + chunk.length, 1024);
  const archive = new Uint8Array(size);
  let offset = 0;
  for (const chunk of chunks) {
    archive.set(chunk, offset);
    offset += chunk.length;
  }
  return archive;
}
