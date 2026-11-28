import type { ReactNode } from "react";
import { Callout } from "fumadocs-ui/components/callout";

// The class a head script puts on <html> when the reader's browser prefers
// Korean over English. The callout is in every English page's HTML and only
// this class makes it visible, so it needs no JavaScript of its own and
// doesn't shift the page once it loads.
export const PREFERS_KOREAN_CLASS = "prefers-ko";

export const PREFERS_KOREAN_SCRIPT = `if (navigator.languages.find((t) => /^(en|ko)\\b/i.test(t))?.toLowerCase().startsWith("ko")) document.documentElement.classList.add("${PREFERS_KOREAN_CLASS}");`;

/** Wraps an English page's content, offering the same page in Korean. */
export function KoreanCallout({ href, children }: { href: string; children?: ReactNode }) {
  return (
    <>
      <Callout lang="ko" className="hidden break-keep [.prefers-ko_&]:flex">
        이 문서는 한국어로도 볼 수 있습니다.{" "}
        <a href={href} className="font-medium underline underline-offset-4">
          한국어로 전환하기
        </a>
      </Callout>
      {children}
    </>
  );
}
