import { createPress } from "fumapress";
import { metaSchema, pageSchema } from "fumapress/schema";
import { defineDocs } from "fumadocs-mdx/macro";
import { defineI18n } from "fumadocs-core/i18n";
import { createOpenAPI } from "fumadocs-openapi/server";
import openapiPlugin from "fumadocs-openapi/press";
import { OpenAPIPage } from "./src/components/openapi-page";
import { KoreanCallout, PREFERS_KOREAN_SCRIPT } from "./src/components/korean-callout";

const docs = defineDocs({
  dir: "content",
  docs: {
    async: true,
    schema: pageSchema,
    postprocess: {
      includeProcessedMarkdown: true,
    },
  },
  meta: {
    schema: metaSchema,
  },
});

// English pages live at content/<page>.mdx and stay at /docs/<page>; a Korean
// translation is content/<page>.ko.mdx (and meta.ko.json) at /docs/ko/<page>.
// A page with no translation falls back to English, marked noindex.
const i18n = defineI18n({
  languages: ["en", "ko"],
  defaultLanguage: "en",
  hideLocale: "default-locale",
});

// The API reference. The spec is generated from crates/api, which also holds
// its descriptions as doc comments: do not edit the JSON by hand. After a
// change there, run `UPDATE_OPENAPI=1 cargo test -p api openapi`.
const openapi = createOpenAPI({
  input: { external: "./openapi/external.json" },
});

export default createPress(
  {
    docs: docs.toFumadocsSource(),
    // English only; the other languages show the same pages.
    openapi: await openapi.staticSource({ baseDir: "api", groupBy: "tag" }),
  },
  { i18n },
)
  .plugins(openapiPlugin({ server: openapi, ClientAPIPage: OpenAPIPage }), {
    name: "korean-callout",
    // English pages open with a note linking to the Korean page, shown only to
    // readers whose browser prefers Korean (see PREFERS_KOREAN_SCRIPT).
    slots({ lang, page }) {
      // The API reference has no Korean translation.
      if (lang !== "en" || !page || page.slugs[0] === "api") return;
      const href = this.absoluteUrl(this.localizePath("ko", `/${page.slugs.join("/")}`));
      return [{ name: "korean-callout", region: "body-wrapper", component: KoreanCallout, props: { href } }];
    },
  })
  .config({
    site: {
      name: "Faber",
    },
    head: [{ tag: "script", children: PREFERS_KOREAN_SCRIPT }],
    ui: {
      translations: i18n.translations().add({
        en: { displayName: "English" },
        ko: {
          displayName: "한국어",
          "Search(search trigger)": "검색",
          "Search(search dialog)": "문서 검색",
          "No results found(search dialog)": "검색 결과가 없습니다",
          "Search failed(search dialog)": "검색에 실패했습니다",
          "On this page(table of contents)": "이 페이지의 내용",
          "No Headings(table of contents)": "제목 없음",
          "Table of Contents(inline table of contents)": "목차",
          "Next Page(pagination)": "다음",
          "Previous Page(pagination)": "이전",
          "Last updated on(page footer)": "마지막 수정",
          "Choose a language(language switcher)": "언어 선택",
          "Language(language switcher)": "언어",
          "Theme(site menu)": "테마",
          "Skip to Content(skip link)": "본문으로 건너뛰기",
          "Show Sidebar(sidebar)": "사이드바 열기",
          "Hide Sidebar(sidebar)": "사이드바 닫기",
          "Copy Markdown(page actions)": "Markdown 복사",
          "Copied Markdown(page actions)": "복사됨",
          "View as Markdown(page actions)": "Markdown으로 보기",
          "Open(page actions)": "열기",
        },
      }),
    },
  });
