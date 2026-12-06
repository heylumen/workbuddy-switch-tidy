import { CircleAlert, CircleCheck, CircleSlash, Loader2 } from "lucide-react";

import { Badge } from "@/components/ui/badge";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Button } from "@/components/ui/button";

/** 单组同步结果：只区分用户会采取不同动作的几类。 */
export type BulkSyncStatus = "synced" | "skipped" | "failed" | "oversized";

export interface BulkSyncResultItem {
  groupId: string;
  title: string;
  status: BulkSyncStatus;
  /** 后端或异常给出的原因；成功时说明同步了多少条。 */
  message: string;
}

export interface BulkSyncReport {
  items: BulkSyncResultItem[];
  synced: number;
  skipped: number;
  errors: number;
  oversized: number;
  cancelled: boolean;
  /** 计划同步的组数（取消时用于显示「未处理 N 组」）。 */
  total: number;
}

const STATUS_META: Record<
  BulkSyncStatus,
  { label: string; className: string; icon: typeof CircleCheck }
> = {
  synced: {
    label: "已同步",
    className: "border-emerald-500/40 text-emerald-700 dark:text-emerald-400",
    icon: CircleCheck,
  },
  skipped: { label: "已跳过", className: "border-border text-muted-foreground", icon: CircleSlash },
  failed: {
    label: "失败",
    className: "border-destructive/40 text-destructive",
    icon: CircleAlert,
  },
  oversized: {
    label: "超大未同步",
    className: "border-amber-500/40 text-amber-700 dark:text-amber-400",
    icon: CircleAlert,
  },
};

/**
 * 一键同步的结果明细。
 *
 * 为什么要有这个面板：一次全量同步会横跨几百个组，`toast` 只能报总数，
 * 「哪几个组被跳过、为什么」根本无处可查，用户只能挨个点开看。这里逐组列出。
 */
export function BulkSyncResultDialog({
  report,
  onOpenChange,
  onSync,
}: {
  report: BulkSyncReport | null;
  onOpenChange: (open: boolean) => void;
  /** 关掉面板后自动刷新组列表（结果可能改变组状态）。 */
  onSync?: () => void;
}) {
  const pending = report ? Math.max(0, report.total - report.items.length) : 0;
  return (
    <Dialog open={report !== null} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle>同步结果</DialogTitle>
          <DialogDescription>
            {report
              ? `计划 ${report.total} 组：同步 ${report.synced} 条，跳过 ${report.skipped} 条${
                  report.errors > 0 ? `，失败 ${report.errors} 组` : ""
                }${report.oversized > 0 ? `，超大 ${report.oversized} 组` : ""}${
                  report.cancelled ? `，已取消（${pending} 组未处理）` : ""
                }`
              : ""}
          </DialogDescription>
        </DialogHeader>

        {report && report.items.length === 0 ? (
          <p className="text-sm text-muted-foreground">没有任何组被处理。</p>
        ) : (
          <div className="max-h-[min(24rem,50vh)] space-y-1.5 overflow-y-auto pr-1">
            {report?.items.map((item) => {
              const meta = STATUS_META[item.status];
              const Icon = meta.icon;
              return (
                <div
                  key={item.groupId}
                  className="flex min-w-0 items-start gap-2 rounded-md border p-2"
                >
                  <Icon className="mt-0.5 size-3.5 shrink-0" />
                  <div className="min-w-0 flex-1">
                    <div className="flex min-w-0 items-center gap-2">
                      <span className="min-w-0 truncate text-sm">{item.title}</span>
                      <Badge variant="outline" className={meta.className}>
                        {meta.label}
                      </Badge>
                    </div>
                    {item.message && (
                      <p className="mt-0.5 break-all text-[11px] text-muted-foreground">
                        {item.message}
                      </p>
                    )}
                  </div>
                </div>
              );
            })}
          </div>
        )}

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)}>
            关闭
          </Button>
          <Button
            onClick={() => {
              onOpenChange(false);
              onSync?.();
            }}
          >
            刷新列表
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** 同步进行时的进度条文案：`done/total`，避免「卡住了」的错觉。 */
export function BulkSyncProgress({ done, total }: { done: number; total: number }) {
  return (
    <span className="flex items-center gap-1.5 text-xs text-muted-foreground">
      <Loader2 className="size-3.5 animate-spin" />
      正在同步 {done}/{total} 组
    </span>
  );
}
