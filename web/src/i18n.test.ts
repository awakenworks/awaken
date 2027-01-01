import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { directionOf, inspectTranslationCatalog } from "@awaken/ui/i18n";
import { expect, test } from "vitest";
import { AGENTS_LOCALES, AgentsI18nProvider, useAgentsI18n } from "./i18n";
import en from "./locales/en";
import zh from "./locales/zh";
import ja from "./locales/ja";
import ar from "./locales/ar";

const catalogParts = import.meta.glob<Record<string, string>>("./locales/*/*.json", { eager: true, import: "default" });

test.each([
  ["Connected", "已连接", "接続済み", "متصل"],
  ["Not connected", "未连接", "未接続", "غير متصل"],
  ["Agent", "Agent", "エージェント", "وكيل"],
  ["Skill", "技能", "スキル", "مهارة"],
  ["Skills", "技能", "スキル", "المهارات"],
  ["Model", "模型", "モデル", "نموذج"],
  ["revision", "修订", "リビジョン", "مراجعة"],
  ["draft", "草稿", "下書き", "مسودة"],
  ["running", "运行中", "実行中", "قيد التشغيل"],
  ["unknown", "未知", "不明", "مجهول"],
])("core glossary keeps %s a product term in every language", (key, chinese, japanese, arabic) => {
  // DT-GLOSSARY: C1 a reused core noun/status in any product domain; C2
  // admitted locale. R1 -> the same meaning in the original catalog owner,
  // never an added particle, training, running-as-sport or an imperative to
  // disconnect. English protocol names (and Chinese Agent) intentionally keep
  // their spelling; this is semantic coverage beside the existing structural
  // parity check, not another translation table used by the application.
  expect((zh as Record<string, string>)[key]).toBe(chinese);
  expect((ja as Record<string, string>)[key]).toBe(japanese);
  expect((ar as Record<string, string>)[key]).toBe(arabic);
});

test.each([["zh", zh], ["ja", ja], ["ar", ar]] as const)("%s keeps display coordinates and time units free of invented facts", (_locale, catalog) => {
  // DT-DISPLAY: C1 name/version coordinate -> original v marker; C2 seconds
  // -> a time unit; C3 adjacent Chinese ideographs -> no machine-added spaces.
  // R1 formatting never adds currency, a lawsuit or a locale annotation. The
  // ordinary placeholder multiset guard still owns interpolation identity.
  expect(catalog["{value0} · v{value1}"]).toContain("v{value1}");
  expect(catalog["{value0} {value1}"]).toBe("{value0} {value1}");
  expect(catalog["{value0}s"]).toMatch(/秒|ثانية/);
  if (_locale === "zh") for (const value of Object.values(catalog)) expect(value).not.toMatch(/\p{Script=Han} +\p{Script=Han}/u);
});

test.each([["en", en], ["zh", zh], ["ja", ja], ["ar", ar]] as const)("%s preserves the executable MCP command example", (_locale, catalog) => {
  // DT-MCP-COPY C1 any admitted locale + C2 executable placeholder -> R1
  // byte-identical command, not a translated playwright noun or annotated
  // package name. This is input guidance, not permission to execute the example.
  expect(catalog["playwright-mcp"]).toBe("playwright-mcp");
});

test.each([["en", en], ["zh", zh], ["ja", ja], ["ar", ar]] as const)("%s distinguishes revoking access from cancelling a dialog", (_locale, catalog) => {
  // DT-AUTH-COPY: destructive access revocation + adjacent Cancel -> distinct
  // accessible names. Colour or button order cannot carry this distinction;
  // the pointer/RTL browser case must select the intended operation by name.
  expect(catalog.Revoke.trim()).not.toBe(catalog.Cancel.trim());
  expect(catalog.Revoked.trim()).toBeTruthy();
});

test("Arabic execution guidance retains approval and actionable publish recovery", () => {
  // DT-AR-SAFETY C1 provider execution -> cannot intercept each call; C2
  // explicit Awaken execution -> approval retained. R1 preserve those choices
  // and the placeholder, never describe process execution as capital punishment.
  // C3 blocked publication -> R2 all four original repair choices remain visible,
  // not a shortened refusal with no next step. Catalog admission owns key parity.
  const approval = ar["{value0} runs inside the model provider, so Awaken cannot pause each call. Choose Awaken-hosted execution to keep approval, or explicitly allow provider execution."];
  expect(approval).toContain("{value0}");
  expect(approval).toContain("الموافقة");
  expect(approval).toContain("اسمح صراحةً");
  expect(approval).not.toContain("الإعدام");
  const recovery = ar["Publishing is blocked until these tools have a verified execution path: {value0}. Refresh Runtime status, repair the ACP bridge, switch Runtime, or remove them."];
  for (const choice of ["حدّث", "أصلح جسر ACP", "اختر بيئة تشغيل أخرى", "أزل"]) expect(recovery).toContain(choice);
  // C4 compact copilot guidance -> actual Arabic and an imperative setup
  // action, never partial English or a claim that configuration is complete.
  expect(ar["Complete supported setup"]).toContain("أكمل");
  expect(ar["The current page and Workspace are included automatically."]).toContain("تلقائيًا");
  const custody = ar["The Assistant never publishes Agents or reveals stored credentials."];
  expect(custody).toContain("بيانات الاعتماد");
  expect(custody).not.toMatch(/The Assistant|or reveals|accreditation/);
});

test.each(["en", "zh", "ja", "ar"])("%s has exactly one owner per message", locale => {
  // A shared key belongs to one domain catalog, never multiple merge inputs.
  // Duplicate keys would otherwise be silently overwritten by the locale index.
  const parts = Object.fromEntries(Object.entries(catalogParts).filter(([path]) => path.startsWith(`./locales/${locale}/`)));
  expect(Object.keys(parts).length).toBeGreaterThan(0);
  expect(inspectTranslationCatalog(en, parts)).toEqual([]);
});

test.each(["en", "zh", "ja", "ar"])("%s can explain page loading failures before a language chunk loads", locale => {
  // DT-BOOT: page/language module unavailable + any admitted locale -> the
  // statically loaded bootstrap owns all recovery copy. Existing catalog
  // parity/one-owner checks reject missing or competing translations.
  const bootstrap = catalogParts[`./locales/${locale}/bootstrap.json`];
  for (const key of ["This page could not load", "Check your connection, then reload this page. Your saved work is unchanged.", "Reload page"]) {
    expect(bootstrap?.[key]?.trim()).toBeTruthy();
  }
});

// C1 admitted locale + English key -> exactly one nonblank translation;
// C2 interpolated values -> same placeholder multiset, including repetitions.
// Missing/extra keys and changed tokens fail before fallback can hide a regression.
test.each([["zh", zh], ["ja", ja], ["ar", ar]] as const)("closes the %s product catalog", (_, catalog) => {
  expect(inspectTranslationCatalog(en, { product: catalog })).toEqual([]);
});

function Probe() {
  const { locale, t } = useAgentsI18n();
  return createElement("output", null, `${locale}:${t("Search…")}`);
}

test("admits Japanese and RTL Arabic beyond the legacy bilingual copy", () => {
  // Decision table: explicit Japanese selects its catalog; explicit Arabic
  // selects its catalog and declares RTL. Both use the same product provider;
  // feature strings absent from those catalogs terminate at English fallback.
  const japanese = renderToStaticMarkup(createElement(AgentsI18nProvider, {
    initialLocale: "ja",
    children: createElement(Probe),
  }));
  const arabic = renderToStaticMarkup(createElement(AgentsI18nProvider, {
    initialLocale: "ar",
    children: createElement(Probe),
  }));
  expect(japanese).toBe("<output>ja:検索…</output>");
  expect(arabic).toBe("<output>ar:بحث…</output>");
  expect(directionOf("ar", AGENTS_LOCALES)).toBe("rtl");
});

test("local identity fallbacks name scope without exposing opaque coordinates", () => {
  // Causes: local/no-directory identity in ZH/JA/AR, with an opaque Workspace
  // ID. Effects: visible labels stay human and native; the real route/credential
  // scope is unchanged and never interpolated into the translated text.
  expect(zh["Local Organization"]).toBe("本地组织");
  expect(ja["Local operator"]).toBe("ローカルの操作者");
  expect(ar["Default Workspace"]).toBe("مساحة العمل الافتراضية");
  expect(ar["{value0} Workspace"]).toBe("مساحة عمل {value0}");
  // C4 account/credential setup or a failed account read -> name an identity,
  // its original Vault and the explicit retry action, never a bank account,
  // invoice, creativity or refund. C5 navigation -> movement within a Workspace.
  // Keep literal values in this existing semantic guard; the catalog inspector
  // above independently owns complete key/placeholder and one-owner coverage.
  for (const [catalog, key, expected] of [
    [ja, "Account and organization", "アカウントと組織"],
    [ja, "Account: {value0}", "アカウント: {value0}"],
    [ja, "Accounts could not be loaded. Use Retry accounts.", "アカウントを読み込めませんでした。「アカウントを再読み込み」で再試行してください。"],
    [ja, "Credential account", "認証アカウント"],
    [ja, "No credential selected", "認証情報が選択されていません"],
    [ja, "No credential selected.", "認証情報が選択されていません。"],
    [ja, "Retry accounts", "アカウントを再読み込み"],
    [ja, "Selected account: {value0}. Vault: {value1}.", "選択中のアカウント: {value0}。Vault: {value1}。"],
    [ja, "Workspace navigation", "ワークスペースのナビゲーション"],
    [ar, "Account and organization", "الحساب والمؤسسة"],
    [ar, "Accounts could not be loaded. Use Retry accounts.", "تعذر تحميل الحسابات. أعد المحاولة عبر «إعادة تحميل الحسابات»."],
    [ar, "Credential account", "حساب بيانات الاعتماد"],
    [ar, "No credential selected.", "لم تُحدّد بيانات اعتماد."],
    [ar, "Retry accounts", "إعادة تحميل الحسابات"],
    [ar, "Selected account: {value0}. Vault: {value1}.", "الحساب المحدد: {value0}. Vault: {value1}."],
    [ar, "Workspace navigation", "التنقل في مساحة العمل"],
  ] as const) expect(catalog[key]).toBe(expected);
});

test("model test fallback reports invalid configuration rather than a model outage", () => {
  // No structured validation issue + admitted locale -> a localized Agent
  // configuration error. It does not claim that the Provider failed or that a
  // Session ran; the existing validation response remains authoritative.
  const key = "Model test Agent is not valid.";
  expect(zh[key]).toBe("用于模型测试的 Agent 配置无效。");
  expect(ja[key]).toBe("モデルテスト用 Agent の設定が無効です。");
  expect(ar[key]).toBe("إعداد Agent الخاص باختبار النموذج غير صالح.");
});

// J4 published snapshots/credential custody/recovery are facts, not book
// publishing or customer case studies. J5 provider disappearance withdraws
// availability, never reverses historical explainability. Every changed copy
// is inventoried here; structural/token checks remain with the original owner.
test.each([
  ["published", "公開済み"],
  ["Deployment", "デプロイメント"],
  ["Unpause", "再開"],
  ["These connections are the immutable Session snapshot. Editing the current Agent affects only future Sessions after publication.", "これらの接続は、この Session に固定された変更不能なスナップショットです。現在の Agent の編集は、公開後に開始する Session にだけ反映されます。"],
  ["This immutable snapshot is pinned to this Session. The links below open the current Agent draft; changes affect only future Sessions after publication.", "この変更不能なスナップショットは、この Session に固定されています。下のリンクは現在の Agent の下書きを開きます。変更が反映されるのは公開後の新しい Session だけです。"],
  ["Inspect published card", "公開済みカードを確認"],
  ["Auxiliary Agents included in this publication", "この公開済みバージョンに含まれる補助 Agent"],
  ["Choose reasoning, speed, processing geography, and exact fallback routes. These settings are reviewed and frozen with the Agent publication.", "推論レベル、速度、処理地域、正確なフォールバック先を選びます。設定はレビューされ、Agent の公開時に固定されます。"],
  ["Only immutable publications appear here. Saving a draft never changes this list or an existing Session.", "ここには変更できない公開済みバージョンだけを表示します。下書きの保存では、この一覧や既存の Session は変わりません。"],
  ["Patterns add matching catalog tools at publication; an unmatched pattern grants nothing.", "公開時に、パターンと一致するカタログツールを追加します。一致しないパターンは権限を与えません。"],
  ["Publication blocked", "公開できません"],
  ["Publishing & starting…", "公開して開始中…"],
  ["Publishing is blocked until these tools have a verified execution path: {value0}. Refresh Runtime status, repair the ACP bridge, switch Runtime, or remove them.", "次のツールの実行経路が確認されるまで公開できません: {value0}。Runtime の状態を更新し、ACP ブリッジを修復するか、Runtime を切り替えるか、該当ツールを削除してください。"],
  ["Resources included in this publication", "この公開済みバージョンに含まれるリソース"],
  ["Saves and checks the draft, then shows the exact changes before publishing", "下書きを保存して確認し、公開前に正確な変更内容を表示します"],
  ["These Agents have no authored roster and are not referenced by another Agent. They remain available for direct use or future collaboration.", "これらの Agent には名簿がなく、他の Agent からも参照されていません。直接利用したり、今後の連携に追加したりできます。"],
  ["This Harness did not negotiate a compatible MCP transport. Awaken read, write, Memory, Skill, and host Web tools will not be available. Choose another ready Runtime or repair the Harness before publishing.", "この Harness では互換性のある MCP トランスポートが確立されていません。Awaken の read、write、Memory、Skill、ホスト Web ツールは利用できません。公開前に別の準備済み Runtime を選ぶか、Harness を修復してください。"],
  ["This page is a workspace projection. Edit a roster from its coordinator so publication review remains the only way relationships become active.", "このページはワークスペースの一覧表示です。担当コーディネーターから構成を編集してください。関係を有効にするには、引き続き公開前のレビューが必要です。"],
  ["You will review the publication diff before the Agent becomes runnable.", "Agent が実行可能になる前に、公開する変更差分を確認します。"],
  ["Admission status for new publications using an offering.", "このモデル提供を新たな公開バージョンで利用できるかを示す状態。"],
  ["Exact secret-free credential revision frozen into the publication.\n\nRuntime may materialize this revision but must never select a different\ncredential. `None` leaves identity selection to Session Vaults; the\nconnection is anonymous only when no Session credential matches.", "公開済みバージョンに固定された、秘密情報を含まない資格情報のリビジョン。\n\nRuntime はこのリビジョンから資格情報を取得できますが、別の資格情報を選んではいけません。`None` の場合、使用する資格情報は Session の Vaults から選択します。一致する資格情報が存在しない場合だけ匿名接続になります。"],
  ["How one exact published Provider candidate obtains access. This is a\nprovider-neutral execution fact: it is neither catalog provenance nor a\ncommercial funding decision.", "特定の公開済み Provider 候補がアクセス権を取得する方法。Provider に依存しない実行時の事実であり、カタログの由来や商用の費用負担を決めるものではありません。"],
  ["Legacy persisted value. New sources of this kind are rejected and existing\nrows cannot materialize: environment discovery may propose configuration,\nbut an operator must persist it as `Vault` before publication/execution.", "保存済みの旧形式の値。この種類の新規ソースは拒否され、既存レコードも実行時には利用できません。環境からの検出は設定候補を提示できますが、公開・実行の前にオペレーターが `Vault` として保存しなければなりません。"],
  ["Obtain short-lived, exact-model access from the platform broker at\nexecution time. No Provider credential or Cloud capability is persisted\nin the local profile or publication.", "実行時にプラットフォームのブローカーから、指定されたモデルの短期アクセス権を取得します。Provider の資格情報や Cloud の権限は、ローカル設定や公開済みバージョンには保存しません。"],
  ["Whether this route may be selected for a new publication. Provider sync is\nnon-destructive: a missing discovered model becomes unavailable instead of\nbeing deleted, so existing immutable publications remain explainable.", "この経路を新しい公開バージョンで選択できるかを示します。Provider の同期では削除を行いません。検出結果から消えたモデルは削除せず利用不可として残すため、既存の変更不能な公開済みバージョンの構成を引き続き確認できます。"],
] as const)("Japanese execution/publication meaning: %s", (key, expected) => {
  expect(ja[key]).toBe(expected);
});

test("Arabic authoring distinguishes execution engine and system instructions", () => {
  // A1 execution engine is not execution time; A2 model instructions are not
  // regulatory rules. Stable keys/wire values retain their original owners.
  expect(ar["Execution runtime"]).toBe("محرك التنفيذ");
  expect(ar["System instructions"]).toBe("تعليمات النظام");
});

test.each([
  ["Manage models", "إدارة النماذج"],
  ["Manage Runtime Secrets", "إدارة أسرار وقت التشغيل"],
  ["A coordinator can contain at most 20 entries.", "يمكن أن تضم قائمة المنسق 20 عنصرًا على الأكثر."],
  ["At most {value0} revisions", "الحد الأقصى للمراجعات: {value0}"],
  ["Allow provider execution", "السماح بالتنفيذ لدى المزوّد"],
  ["Allow background execution", "السماح بالتنفيذ في الخلفية"],
  ["Executed and governed by Awaken", "ينفّذه Awaken ويطبّق عليه الحوكمة"],
  ["Invalid JSON — changes were not applied.", "بيانات JSON غير صالحة؛ لم تُطبَّق التغييرات."],
  ["Ready to run", "جاهز للتشغيل"],
  ["Version used by new Sessions", "الإصدار الذي تستخدمه الجلسات الجديدة"],
  ["Vault credential", "بيانات اعتماد Vault"],
  ["State machine and tool concurrency", "آلة الحالات وتزامن الأدوات"],
  ["Back to primary Agent", "العودة إلى الوكيل الرئيسي"],
] as const)("Arabic authoring retains the original action and bound: %s", (key, expected) => {
  // Cause/effect table: A1 action -> model/secret management, not office hours;
  // A2 upper bound -> at most, never more than; A3 software execution -> run,
  // never capital punishment; A4 parse failure -> no applied changes; A5
  // published-version/Vault/state-machine/parent terms -> their technical owner.
  // These semantic controls complement the existing all-key/placeholder gate,
  // which covers the rest of this catalog's display-copy corrections.
  expect(ar[key]).toBe(expected);
});

test.each([
  "coding-agent", "repo-…", "repo/subdirectory", "step.before_inference",
  "write(file_path ~ \"*\")", "/{value0}", "v{value0}",
  "{value0} · ACP · {value1}",
] as const)("Arabic preserves the executable example or identity: %s", key => {
  // C1 a copied identifier, path, DSL/event name or protocol tag -> byte-exact
  // original; C2 Arabic surrounds it -> labels may translate, tokens may not.
  // Placeholder parity alone cannot catch added spaces, a dropped ACP letter,
  // translated command words or a damaged write expression.
  expect(ar[key]).toBe(key);
});

test("Arabic execution guidance retains ordering, containment and exact recovery", () => {
  // E1 gate before effect, result transition after effect, atomic event update;
  // E2 recovery cannot grant a tool and requires its advertised guarantee;
  // E3 no compatible bridge -> all unavailable capabilities + repair choice;
  // E4 missing credential -> actual setup/verification before publication;
  // E5 user-copyable MCP name and N-message bound keep their exact tokens.
  const phases = ar["Tool violations gate before execution. Result transitions run after execution. Events update atomically."];
  for (const meaning of ["قبل التنفيذ", "بعد التنفيذ", "ذريًا"]) expect(phases).toContain(meaning);
  const recovery = ar["Recovery never grants a tool. Safer replay modes are accepted only when the executable tool advertises the matching guarantee."];
  for (const meaning of ["لا تمنح", "الضمان المطابق"]) expect(recovery).toContain(meaning);
  const bridge = ar["This Harness did not negotiate a compatible MCP transport. Awaken read, write, Memory, Skill, and host Web tools will not be available. Choose another ready Runtime or repair the Harness before publishing."];
  for (const meaning of ["MCP", "قراءة", "الكتابة", "الذاكرة", "المهارات", "الويب", "أصلح", "قبل النشر"]) expect(bridge).toContain(meaning);
  expect(ar["No active credential is available for {value0}. Add and verify one under Runtime secrets before publishing."]).toContain("أضف بيانات اعتماد وتحقق منها");
  expect(ar["Use mcp__server__tool so the runtime can match the discovered tool."]).toContain("mcp__server__tool");
  expect(ar["Keep last N"]).toBe("الاحتفاظ بآخر N رسالة");
});

test("State Machine review and denial retain their technical meaning in every locale", () => {
  // Causes: active authored policy or rejected tool call in JA/AR; effects:
  // the human sees computing-state machinery and an explicit refusal, not an
  // unrelated state apparatus, phonetic nonsense, or religious vocabulary.
  // The exact DSL action `deny` remains unchanged in published snapshots.
  expect(ja["State machine"]).toBe("状態機械");
  expect(ar["State machine"]).toBe("آلة الحالات");
  expect(ja["Deny"]).toBe("拒否");
  expect(ar["Deny"]).toBe("رفض");
});

test("model credential guidance retains availability and authentication meaning", () => {
  // M1 any unavailable source -> inspect Models, without inventing a missing
  // credential diagnosis; M2 a credential is authentication material, not a
  // sample. Both translations retain the same count placeholder and owner.
  expect(ja["{value0} model(s) unavailable — open Models for details."])
    .toBe("{value0} 個のモデルを利用できません。「モデル」で詳細を確認してください。");
  expect(ar["{value0} model credential"]).toBe("بيانات اعتماد نموذج {value0}");
  expect(ar["{value0} model(s) unavailable — open Models for details."])
    .toBe("هناك {value0} من النماذج غير متاحة — افتح «النماذج» للاطلاع على التفاصيل.");
});

test("Arabic authentication recovery asks for sign-in and retry, not a signature or undo", () => {
  // A3 expired authentication -> reauthenticate, then an explicit retry.
  // The translation cannot change the existing 401 event/credential clearing
  // authority or promise that a previous write was rolled back.
  expect(ar["Your session expired. Sign in again, then retry."])
    .toBe("انتهت صلاحية جلستك. سجّل الدخول من جديد، ثم أعد المحاولة.");
});

test("pending-run control never translates cancellation as resumption or lost history", () => {
  // Causes: R1 a healthy tool wait offers End; R2 damaged history offers
  // Recover; R3 the transcript jump targets the latest event in JA/AR.
  // Effects: each admitted locale distinguishes End from Recover, promises
  // retained work after interruption, and labels the jump as navigation.
  // | Rule | Locale | Source state | Required meaning |
  // |---|---|---|---|
  // | C1 | zh/ja/ar | pending | end without approval |
  // | C2 | zh/ja/ar | damaged | recovery, not continuation |
  // | C3 | ja/ar | any | latest event, not article/person |
  expect(zh["End pending run"]).toBe("结束待确认的运行");
  expect(ja["End pending run"]).toBe("保留中の実行を終了");
  expect(ar["End pending run"]).toBe("إنهاء التشغيل المعلّق");
  expect(ja["Recover run"]).toBe("実行を復旧");
  expect(ar["Recover run"]).toBe("استعادة التشغيل");
  expect(ja["Latest"]).toBe("最新へ");
  expect(ar["Latest"]).toBe("الانتقال إلى الأحدث");
  expect(ja["The current model turn is interrupted. The conversation and completed work remain available, and you can send a new message afterwards."])
    .toContain("残り");
});

test("Quickstart Session guidance describes only the read-back revision and events", () => {
  // Q1 a presentational query without a Session receipt cannot certify a
  // publication or first-message effect; Q2 an admitted Session can show its
  // immutable Agent revision and events without claiming the run succeeded.
  // All catalogs preserve that distinction while route and Session authority
  // remain with the existing query/Managed API owners.
  const key = "This Session uses the Agent revision shown below. Review its recorded events, then connect the same Agent from your trusted backend with the Managed Agents SDK.";
  expect(en[key]).toBe(key);
  expect(zh[key]).toBe("此 Session 使用下方显示的 Agent 版本。先核对已记录的事件，再从可信后端通过 Managed Agents SDK 接入同一个 Agent。");
  expect(ja[key]).toBe("このセッションは以下に表示された Agent リビジョンを使用します。記録されたイベントを確認してから、信頼できるバックエンドで Managed Agents SDK を使い、同じ Agent に接続してください。");
  expect(ar[key]).toBe("تستخدم هذه الجلسة إصدار Agent المعروض أدناه. راجع أحداث الجلسة المسجلة، ثم صِل Agent نفسه من خادمك الموثوق باستخدام Managed Agents SDK.");
});

test.each([
  ["zh", zh, "仪表盘", "运行概览", "审计日志", "前往访问控制", "前往 Agents 列表", "前往会话"],
  ["ja", ja, "ダッシュボード", "実行ダッシュボード", "監査ログ", "アクセス管理を開く", "エージェント一覧を開く", "セッション一覧を開く"],
  ["ar", ar, "لوحة المعلومات", "لوحة معلومات التشغيل", "سجل التدقيق", "فتح إدارة الوصول", "فتح قائمة الوكلاء", "الانتقال إلى الجلسات"],
] as const)("%s gated destinations retain their navigation meaning", (_locale, catalog, dashboard, runDashboard, audit, access, agents, sessions) => {
  // Decision rows: G1 a gated route title names its destination, not a camera,
  // wiring board, physical running or account audit; G2 a fallback is a navigation action to
  // Access/Agents/Sessions, never an open-access policy or completed Session.
  // PageIntentHeader owns the sole title; GatedPage owns only probe and action.
  expect([catalog.Dashboard, catalog["Run dashboard"], catalog["Audit log"], catalog["Open Access"], catalog["Open Agents"], catalog["Open Sessions"]])
    .toEqual([dashboard, runDashboard, audit, access, agents, sessions]);
});

test.each([
  ["zh", zh, "打开完整会话", "在编辑器打开", "前往模型列表", "打开密钥组", "正在运行"],
  ["ja", ja, "セッション全体を開く", "エディタで開く", "モデル一覧を開く", "Vault を開く", "実行中"],
  ["ar", ar, "فتح الجلسة كاملة", "فتح في المحرر", "فتح قائمة النماذج", "فتح الخزنة", "قيد التشغيل الآن"],
] as const)("%s navigation actions and live status remain distinct", (_locale, catalog, session, editor, models, vault, running) => {
  // N1 an explicit Open action -> navigation to the existing destination, not
  // a claim that it was opened already; N2 Running now -> an observed state,
  // not an imperative to start another Run. Stable routes/status facts stay
  // with their original owners; these rows change presentation only.
  expect([catalog["Open full Session"], catalog["Open in editor"], catalog["Open Models"], catalog["Open Vault"], catalog["Running now"]])
    .toEqual([session, editor, models, vault, running]);
});

test("Dream automation conflict copy asks for an explicit choice without promising a merge", () => {
  // D1 external policy changes while a human edits -> visible server/local
  // distinction; D2 Keep permits an explicit replacement, not an automatic
  // merge or rollback. Three non-English catalogs keep the same consequence.
  for (const [catalog, title, keep] of [
    [zh, "服务端自动化设置已更新", "保留我的编辑并允许保存"],
    [ja, "サーバー上の自動化設定が更新されました", "編集内容を保持して保存を許可"],
    [ar, "تغيّرت إعدادات التشغيل الآلي على الخادم", "الإبقاء على تعديلاتي والسماح بالحفظ"],
  ] as const) {
    expect(catalog["Automation changed on the server"]).toBe(title);
    expect(catalog["Keep my edits and allow save"]).toBe(keep);
  }
});

test("Arabic notification dismissal means close the notification, not employment dismissal", () => {
  // A4 dismiss control -> remove only this notification; the word cannot
  // imply a different domain action. The shared Toast dismiss owner is unchanged.
  expect(ar["Dismiss notification"]).toBe("إغلاق الإشعار");
  expect(ar["Correlation ID: {value0}"]).toBe("معرّف الارتباط: {value0}");
  expect(ar["Command palette"]).toBe("لوحة الأوامر");
});

test("Japanese authoring labels describe draft intent rather than unrelated business terms", () => {
  // J1 instruction editing -> instructions, never customer case studies;
  // J2 dirty Draft -> unsaved, never irregular business hours; J3 review/publish
  // -> software publication, not book publishing. These exact semantic rows
  // supplement catalog shape and remain the same business/wire keys.
  expect(ja.Instructions).toBe("指示");
  expect(ja.unsaved).toBe("未保存");
  expect(ja["Review & publish"]).toBe("確認して公開");
  expect(ja["Create Agent"]).toBe("Agent を作成");
  expect(ja["Prompt, capabilities and knowledge"]).toBe("指示・機能・知識");
  expect(ja["Agent id"]).toBe("Agent ID");
  // J4 immutable identity and a persistent Agent role are software concepts,
  // never a horse stable, physical durability or a person's name (Shown).
  // J5 connection state and optional controls use ordinary Japanese labels.
  expect(ja["Agent ID"]).toBe("Agent ID");
  expect(ja["Stable Agent ID"]).toBe("固定の Agent ID");
  expect(ja.Advanced).toBe("詳細設定");
  expect(ja.connected).toBe("接続済み");
  expect(ja["Shown to orchestrators for delegation. It is not part of the system prompt."])
    .toBe("タスクを委任する際、オーケストレーターに表示されます。システムプロンプトには含まれません。");
  expect(ja["The Agent's durable role and behavior. Resource-specific guidance belongs under Memory & resources."])
    .toBe("Agent の役割や振る舞いを指定します。リソースごとの指示はメモリやリソース側に設定してください。");
});

test.each([
  ["zh", zh, ["线程", "工具", "可安全重放"]],
  ["ja", ja, ["スレッド", "ツール", "安全に再実行"]],
  ["ar", ar, ["سلسلة المحادثة", "أداة", "إعادة تنفيذ آمنة"]],
] as const)("%s presents advanced wire choices as human labels", (_, catalog, labels) => {
  // Cause/effect table: a stable wire value remains the submitted option value;
  // an admitted non-English locale changes only its visible label. R1 scope,
  // R2 trigger and R3 recovery each require a human translation, so internal
  // values such as thread/tool/replay_safe never become the product copy.
  expect([catalog.Thread, catalog.Tool, catalog["Replay safe"]]).toEqual(labels);
  expect(labels).not.toContain("thread");
  expect(labels).not.toContain("tool");
  expect(labels).not.toContain("replay_safe");
});
