import { asMarkdown, md } from 'fumapress/markdown';
import { Callout } from 'fumadocs-ui/components/callout';
import { Bot } from 'lucide-react';
import type { ReactNode } from 'react';

const titles = {
  en: 'If you are an agent',
  ko: '에이전트인 경우',
} as const;

type Lang = keyof typeof titles;

export function AgentInstruction({ lang = 'en', children }: { lang?: Lang; children: ReactNode }) {
  const target = asMarkdown();
  const title = titles[lang];

  if (target === 'search') return null;
  if (target) return md.linePrefix('> ')`**${title}**\n\n${children}`;

  return (
    <Callout type="idea" icon={<Bot />} title={title}>
      {children}
    </Callout>
  );
}
