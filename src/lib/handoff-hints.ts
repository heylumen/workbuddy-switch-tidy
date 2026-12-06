import { formatBytes } from "@/lib/format-bytes";

/**
 * 勾选会话的处理方式：`move` = 归属迁移（零拷贝），`copy` = 复制副本。
 *
 * 默认 `move`：本机实测 50 GB 正文里 88.4% 是关联组成员，同一段对话被逐个账号
 * 复制出来（28 个组各 13 份）；迁移只是一条 `UPDATE`，不产生任何副本。
 * 但迁移会被「已登记云端映射」「已有关联组」两条守卫拒绝（实测 98.7% 有映射），
 * 所以复制必须保留为显式选项。
 */
export type HandoffMode = "move" | "copy";

export interface HandoffHintInput {
  mode: HandoffMode;
  /** 已勾选会话数。 */
  copyCount: number;
  /** 已勾选的关联会话同步数。 */
  syncCount: number;
  /** 已勾选会话的正文合计字节。 */
  selectedBytes: number;
  /** 后端生效的单次复制总量上限（字节）。 */
  limitBytes: number;
  /** 同步里选择「覆盖」的条目数。 */
  overwriteCount: number;
  /** 已勾选会话里「已在多个账号有副本」的个数。 */
  duplicatingCount: number;
  /** 已勾选会话里最多那份副本数（用于「最多 N 个账号」）。 */
  maxLinkedMembers: number;
}

export interface HandoffHints {
  verb: "迁移" | "复制";
  summaryMain: string;
  summarySub: string | null;
  overBudget: boolean;
  /** 体积/副本提示只在复制模式出现——迁移不产生副本，谈体积与上限会误导。 */
  showVolumeHint: boolean;
  showDuplicateHint: boolean;
  /** 复制模式下的体积说明（正常）。 */
  volumeNote: string | null;
  /** 复制模式下超限的告警；迁移模式恒为 null。 */
  budgetWarning: string | null;
  /** 「已在 N 个账号有副本」的告警；只有复制模式才有意义。 */
  duplicateWarning: string | null;
}

/**
 * 把界面上所有「随处理方式变化」的文案集中成纯函数。
 *
 * 抽出来的直接原因是两个真实缺陷：迁移模式下曾显示「超出单次复制上限，本次复制
 * 会被拒绝」「N 个会替换目标账号的完整内容」——这两句属于复制语义，会把用户从
 * 默认路径上劝退。这类文案分支现在有单测锁定，不再靠人肉检查。
 */
export function deriveHandoffHints(input: HandoffHintInput): HandoffHints {
  const isCopy = input.mode === "copy";
  const verb = isCopy ? "复制" : "迁移";
  const overBudget = isCopy && input.selectedBytes > input.limitBytes;

  const summaryMain =
    input.copyCount > 0 && input.syncCount > 0
      ? `将${verb} ${input.copyCount} 个、同步 ${input.syncCount} 个关联会话`
      : input.copyCount > 0
        ? `将${verb} ${input.copyCount} 个会话`
        : input.syncCount > 0
          ? `将同步 ${input.syncCount} 个关联会话`
          : "本次仅切换账号";

  // 复制语义的两条提示只在复制模式成立。
  let summarySub: string | null;
  if (overBudget) {
    summarySub = `合计 ${formatBytes(input.selectedBytes)} 超出单次复制上限，本次复制会被拒绝（可先取消勾选，或改用关联会话）`;
  } else if (isCopy && input.overwriteCount > 0) {
    summarySub = `其中 ${input.overwriteCount} 个会替换目标账号的完整内容`;
  } else if (input.copyCount === 0 && input.syncCount === 0) {
    summarySub = "未选择复制或同步会话";
  } else if (input.copyCount === 0) {
    summarySub = isCopy ? "未选择要复制的会话" : "未选择要迁移的会话";
  } else if (input.syncCount === 0) {
    summarySub = "未选择同步会话";
  } else {
    summarySub = null;
  }

  const showVolumeHint = isCopy && input.copyCount > 0;
  const volumeNote = showVolumeHint
    ? `已选 ${input.copyCount} 个、合计 ${formatBytes(input.selectedBytes)}：复制会在目标账号各存一份同等体积的完整正文。`
    : null;
  const budgetWarning = overBudget
    ? `已选 ${input.copyCount} 个、合计 ${formatBytes(input.selectedBytes)}，超过单次复制上限 ${formatBytes(
        input.limitBytes,
      )}：提交后这批会话不会被复制（账号仍会切换）。同一段对话要在多个账号继续用，建议改用「关联会话」，不必复制。`
    : null;

  const showDuplicateHint = isCopy && input.duplicatingCount > 0;
  const duplicateWarning = showDuplicateHint
    ? `其中 ${input.duplicatingCount} 个会话已经在其他账号有副本（最多 ${input.maxLinkedMembers} 个账号）。同一段对话继续复制只会让磁盘成倍增长，建议改用「关联会话」同步。`
    : null;

  return {
    verb,
    summaryMain,
    summarySub,
    overBudget,
    showVolumeHint,
    showDuplicateHint,
    volumeNote,
    budgetWarning,
    duplicateWarning,
  };
}
