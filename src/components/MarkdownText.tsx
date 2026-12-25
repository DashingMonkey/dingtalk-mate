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
          a: ({ node: _node, href, children, ...rest }) => {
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
          table: ({ node: _node, children, ...rest }) => (
            <ScrollArea axis="x" className="md-table-wrap">
              <table {...rest}>{children}</table>
            </ScrollArea>
          ),
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}
