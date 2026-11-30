import { useEffect, useRef, useState } from "react";
import { Check, Copy } from "lucide-react";

import { toast } from "@/components/ui/use-toast";
import { useTranslation } from "@/i18n";
import { commands, events } from "@/lib/bindings";

const MAX_LINES = 2000;

// `seq` is the React key: keyed by array index, every row's text changes once the
// 2000-line window slides, and React repaints the whole list instead of appending one node
type LogEntry = { seq: number; text: string };

const stopListening = (unlisten: () => void) => {
  void Promise.resolve(unlisten()).catch(e => console.error("log unlisten failed", e));
};

export function LogTerminal() {
  const [lines, setLines] = useState<LogEntry[]>([]);
  const scrollRef = useRef<HTMLDivElement>(null);
  const pinnedRef = useRef(true);
  const pending = useRef<LogEntry[]>([]);
  const flushHandle = useRef<number | undefined>(undefined);
  const nextSeq = useRef(0);
  const copiedTimer = useRef<number | undefined>(undefined);
  const [copied, setCopied] = useState(false);
  const { t } = useTranslation();

  useEffect(() => () => window.clearTimeout(copiedTimer.current), []);

  // through the host's own clipboard API: the webview's needs focus and a user-activation window
  // that a long log can outlast
  const copyLogs = async () => {
    const text = lines.concat(pending.current).map(line => line.text).join("\n");
    const result = await commands.copyToClipboard(text).catch((e: unknown) => ({ status: "error" as const, error: String(e) }));
    if (result.status === "ok") {
      setCopied(true);
      window.clearTimeout(copiedTimer.current);
      copiedTimer.current = window.setTimeout(() => setCopied(false), 1500);
      return;
    }
    console.error("copying the logs failed", result.error);
    toast({
      variant: "destructive",
      title: t("toasts.clipboard.copyFailedTitle"),
      description: t("toasts.clipboard.copyFailedDescription"),
    });
  };

  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | undefined;
    const flush = () => {
      flushHandle.current = undefined;
      const batch = pending.current;
      if (!batch.length) return;
      pending.current = [];
      setLines(prev => {
        const next = prev.concat(batch);
        return next.length > MAX_LINES ? next.slice(next.length - MAX_LINES) : next;
      });
    };
    void (async () => {
      let backlogFailed = false;
      try {
        const backlog = await commands.getLogBacklog();
        if (!active) return;
        setLines(backlog.map(text => ({ seq: nextSeq.current++, text })));
      } catch (e) {
        console.error("log backlog read failed", e);
        backlogFailed = true;
      }
      if (!active) return;
      try {
        // a device join, an encoder negotiation or a cloud reconnect storm arrives as a
        // burst: one commit per animation frame
        const off = await events.logLine.listen(event => {
          pending.current.push({ seq: nextSeq.current++, text: event.payload });
          if (flushHandle.current === undefined) {
            flushHandle.current = window.requestAnimationFrame(flush);
          }
        });
        if (!active) {
          stopListening(off);
          return;
        }
        unlisten = off;
        if (backlogFailed) {
          toast({
            variant: "destructive",
            title: t("toasts.logs.backlogFailedTitle"),
            description: t("toasts.logs.backlogFailedDescription"),
          });
        }
      } catch (e) {
        console.error("log stream subscribe failed", e);
        if (!active) return;
        toast({
          variant: "destructive",
          title: t("toasts.logs.streamFailedTitle"),
          description: t("toasts.logs.streamFailedDescription"),
        });
      }
    })();
    return () => {
      active = false;
      if (flushHandle.current !== undefined) window.cancelAnimationFrame(flushHandle.current);
      flushHandle.current = undefined;
      pending.current = [];
      if (unlisten) stopListening(unlisten);
      // the host cannot see that the listener is gone, and keeps batching LogLine events
      // until it is told
      void commands.setLogStreaming(false).catch(e => console.error("log stream disarm failed", e));
    };
  }, []);

  useEffect(() => {
    const el = scrollRef.current;
    if (el && pinnedRef.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, [lines]);

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    pinnedRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24;
  };

  return (
    <div className="space-y-2">
      <div className="flex items-center justify-end">
        <button
          type="button"
          className="mr-4 inline-flex items-center text-xs text-muted-foreground hover:text-foreground transition-colors disabled:opacity-50"
          disabled={lines.length === 0}
          onClick={() => void copyLogs()}
        >
          <span className="mr-1 grid">
            <Copy
              size={12}
              className={`col-start-1 row-start-1 transition-all duration-200 ${copied ? "scale-50 opacity-0" : "scale-100 opacity-100"}`}
            />
            <Check
              size={12}
              className={`col-start-1 row-start-1 text-green-500 transition-all duration-200 ${copied ? "scale-100 opacity-100" : "scale-50 opacity-0"}`}
            />
          </span>
          {copied ? t("logTerminal.copied") : t("logTerminal.copy")}
        </button>
        <button
          type="button"
          className="text-xs text-muted-foreground hover:text-foreground transition-colors"
          onClick={() => { pending.current = []; setLines([]); }}
        >
          Clear
        </button>
      </div>
      <div
        ref={scrollRef}
        onScroll={handleScroll}
        className="h-72 w-full overflow-y-auto rounded-md border bg-zinc-950 p-3 font-mono text-xs leading-relaxed text-zinc-200"
      >
        {lines.length === 0 ? (
          <div className="text-zinc-500">Waiting for logs…</div>
        ) : (
          lines.map(line => (
            <div key={line.seq} className="whitespace-pre-wrap break-all">
              {line.text || " "}
            </div>
          ))
        )}
      </div>
    </div>
  );
}
