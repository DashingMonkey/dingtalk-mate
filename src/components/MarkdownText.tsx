import { memo, type MouseEvent } from 'react';
import ReactMarkdown, { type Components } from 'react-markdown';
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

function handleLinkClick(e: MouseEvent<HTMLAnchorElement>, href?: string) {
  e.preventDefault();
  const safeUrl = parseSafeHttpUrl(href);
  if (!safeUrl) return;
  if (isTauriRuntime()) {
    void rpc('app.openExternal', { url: safeUrl }).catch(() => {});
  } else {
    window.open(safeUrl, '_blank', 'noopener,noreferrer');
  }
}

const REMARK_PLUGINS = [remarkGfm];

const MARKDOWN_COMPONENTS: Components = {
  // 禁用 AI 报告中的远程/伪造图片标签，防止外部追踪像素或伪造 UI 欺骗
  img: () => null,
  a: ({ node: _node, href, title: _ignoredTitle, children, ...rest }) => {
    const safeUrl = parseSafeHttpUrl(href);
    return (
      <a
        {...rest}
        href={safeUrl ?? undefined}
        title={safeUrl ?? undefined}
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
};

export const MarkdownText = memo(function MarkdownText({ text }: { text: string }) {
  return (
    <div className="md">
      <ReactMarkdown remarkPlugins={REMARK_PLUGINS} components={MARKDOWN_COMPONENTS}>
        {text}
      </ReactMarkdown>
    </div>
  );
});
