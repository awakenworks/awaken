// Documentation build adapter only. The page's existing generators own every
// example/message; consumers receive hash-bound Markdown, never another template.
import { createServer } from "vite";
import { mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { resolve, isAbsolute, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { translate } from "@awaken/ui/i18n";

const output=process.argv[2];
if(!output||!isAbsolute(output))throw new Error("Pass an absolute output directory: pnpm docs:integration /path/to/output");
const root=resolve(dirname(fileURLToPath(import.meta.url)),"..");
const server=await createServer({root,server:{middlewareMode:true},appType:"custom"});
try {
  const {integrationMarkdown}=await server.ssrLoadModule("/src/lib/integration-guide.ts");
  const {PROTOCOLS}=await server.ssrLoadModule("/src/lib/protocol-guide.ts");
  const {PROTOCOL_HELP}=await server.ssrLoadModule("/src/surfaces/protocols.tsx");
  const {AGENTS_LOCALES}=await server.ssrLoadModule("/src/i18n.tsx");
  const catalogs={};
  for(const locale of ["en","zh"])catalogs[locale]=(await server.ssrLoadModule(`/src/locales/${locale}/index.ts`)).default;
  const sha=bytes=>createHash("sha256").update(bytes).digest("hex");
  const sources={};
  for(const path of ["src/lib/integration-guide.ts","src/lib/sdk-examples.ts","src/lib/protocol-guide.ts","src/surfaces/protocols.tsx","package.json","../packages/managed-sdk-oracle/package.json",
    "../docs/llms.txt","../docs/llms-app-starter.en.md","../docs/llms-app-starter.zh.md","../docs/protocols/llm-gateway.md","../docs/guides/rust-embedded-agent.md",
    "../examples/application/managed.mjs","../examples/application/support.mjs","../examples/application/src/Chat.tsx","../examples/application/src/browser-access.ts","../examples/application/package.json"])sources[path]=sha(await readFile(resolve(root,path)));
  for(const locale of ["en","zh"])for(const file of (await readdir(resolve(root,`src/locales/${locale}`))).sort()) {
    if(!file.endsWith(".json")&&!file.endsWith(".ts"))continue;
    const path=`src/locales/${locale}/${file}`;sources[path]=sha(await readFile(resolve(root,path)));
  }
  await mkdir(output,{recursive:true});
  const files=[];
  for(const method of PROTOCOLS)for(const locale of ["en","zh"]) {
    const t=message=>translate({locale,defaultLocale:"en",locales:AGENTS_LOCALES,catalogs},message);
    const markdown=integrationMarkdown({protocol:method.id,locale,baseUrl:"http://127.0.0.1:8080",workspaceId:"default",
      translate:t,credential:t(PROTOCOL_HELP[method.id].credential),
      backendCredential:method.token==="application"?t("Workspace service API key"):undefined,
      authorizationSteps:PROTOCOL_HELP[method.id].steps.map(t),
    });
    const file=`${method.id}.${locale}.md`;await writeFile(resolve(output,file),markdown);
    files.push({file,protocol:method.id,locale,sha256:sha(markdown)});
  }
  const starters=[];
  for(const locale of ["en","zh"]) {
    const file=`llms-app-starter.${locale}.md`;
    const bytes=await readFile(resolve(root,`../docs/${file}`));
    await writeFile(resolve(output,file),bytes);
    starters.push({file,locale,sha256:sha(bytes)});
  }
  // DT-EXPORT: protocol x locale uses the same generator as Download, and
  // llms-app-starter.{en,zh}.md export verbatim from docs/ with exact SHA-256
  // hashes so website importers refuse missing/edited input before mutation.
  await writeFile(resolve(output,"manifest.json"),JSON.stringify({schema_version:1,owner:"Awaken Console integration guide",sources,files,starters},null,2)+"\n");
  console.log(`Exported ${files.length} integration guides and ${starters.length} app starters from existing owners.`);
} finally {await server.close();}
