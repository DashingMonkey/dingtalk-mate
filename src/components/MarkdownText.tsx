import type { MouseEvent } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { isTauriRuntime, rpc } from '../bridge';
import { ScrollArea } from './ScrollArea';

function parseSafeHttpUrl(raw?: string): string | null {
  if (!raw) return null;
  try {
    const parsed = new URL(raw);
    if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') return null;
    if (parsed.username || parsed.password) return null;
    return parsed.toString();
  } catch {
    return null;
  }
}

export function MarkdownText({ text }: { text: string }) {
  const handleLinkClick = (e: MouseEvent<HTMLAnchorElement>, href?: string) => {
    e.preventDefault();
    const safeUrl = parseSafeHttpUrl(href);
    if (!safeUrl) return;
    if (isTauriRuntime()) {
      void rpc('app.openExternal', { url: safeUrl }).catch(() => {});
    } else {
      window.open(safeUrl, '_blank', 'noopener,noreferrer');
    }
  };

  return (
    <div className="md">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          a: ({ href, children, ...rest }) => {
            const safeUrl = parseSafeHttpUrl(href);
            return (
              <a
                {...rest}
                href={safeUrl ?? undefined}
                target="_blank"
                rel="noopener noreferrer"
                onClick={(e) => handleLinkClick(e, href)}
              >
                {children}
              </a>
            );
          },
          pre: ({ children }) => (
            <ScrollArea axis="x" viewportAs="pre">
              {children}
            </ScrollArea>
          ),
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}
