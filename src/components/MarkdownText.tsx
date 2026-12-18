import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { ScrollArea } from './ScrollArea';

export function MarkdownText({ text }: { text: string }) {
  return (
    <div className="md">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          a: (props) => <a {...props} target="_blank" rel="noreferrer" />,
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
