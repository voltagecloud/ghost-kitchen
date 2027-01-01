// Unified top-level Catch-up & Swim-lane Board for Ghost Kitchen (`buzz-channels`).
// Covers both non-software and software channels with Persona attribution,
// `Ready to check` + `✓ Checked` flow, and optional fail-open Order Up summary drill-down.

import { useCallback, useMemo, useState, useSyncExternalStore } from "react";
import { Pressable, ScrollView, Text, View } from "react-native";
import type {
  PluginClientContext,
  PluginScreenProps,
  PluginSidebarItemProps,
} from "@getpaseo/plugin/client";
import { openExternalUrl } from "@getpaseo/plugin/client";
import { SidebarRow } from "@getpaseo/plugin/client/ui";
import type { ActivitySnapshot, InboxSnapshot } from "../shared/contracts";
import {
  BUCKET_META,
  CATCHUP_AGING_THRESHOLDS,
  type CatchupBucket as Bucket,
  EXPEDITER_SCOPE_LINE,
  boardSidebarLabel,
  buildGhostKitchenCatchupBoard,
  deriveCardTiming,
  formatDurationCompact,
  groupCatchupCards,
  hasBlockingBlock,
  normalizedThreadKey,
  resolveAskBlockActionTarget,
  resolveBlockActionOwnership,
  resolveUnstickBlockActionTarget,
  sanitizeCatchupBlocks,
  sanitizeCatchupSourceContext,
  type CatchupBlock,
  type CatchupSourceContext,
} from "../shared/catchup-board.mjs";
import { personColor } from "../shared/colors.mjs";
import { useNowSecs } from "./clock";
import { INBOX_SCREEN } from "./open-thread";
import { createBoardClientStore, type BoardCard as Card } from "./catchup-board-store";
import {
  buildEngineeringDestinations,
  normalizeOrderUpWebRoot,
  sanitizeLinkForDisplay,
  useNoLinkedRuns,
  type BoardRunOpener,
  type UseBoardLinkedRuns,
} from "./catchup-board-linked";

export const BOARD_SCREEN = "buzz-board";

type Colors = PluginScreenProps["theme"]["colors"];
type PhoneFilter = "catchup" | Bucket;
type GroupBy = "priority" | "container" | "actor";

type Lane = ReturnType<typeof groupCatchupCards>[number];

function toneColor(tone: string, c: Colors): string {
  switch (tone) {
    case "danger":
      return c.statusDanger;
    case "warning":
      return c.statusWarning;
    case "accent":
      return c.accent;
    case "success":
      return c.statusSuccess;
    default:
      return c.foregroundMuted;
  }
}

function CardButton({
  label,
  onPress,
  c,
  tone = "subtle",
  disabled = false,
  a11y,
}: {
  label: string;
  onPress: () => void;
  c: Colors;
  tone?: "primary" | "subtle" | "success" | "warning";
  disabled?: boolean;
  a11y?: string;
}) {
  const bg =
    tone === "primary"
      ? c.accent
      : tone === "success" || tone === "warning"
        ? c.surface2
        : "transparent";
  const fg =
    tone === "primary"
      ? c.accentForeground
      : tone === "success"
        ? c.statusSuccess
        : tone === "warning"
          ? c.statusWarning
          : c.foreground;
  const borderColor =
    tone === "primary"
      ? c.accent
      : tone === "success"
        ? c.statusSuccess
        : tone === "warning"
          ? c.statusWarning
          : c.border;

  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={a11y ?? label}
      accessibilityState={{ disabled }}
      disabled={disabled}
      onPress={onPress}
      style={({ pressed }) => ({
        minHeight: 44,
        minWidth: 44,
        justifyContent: "center",
        alignItems: "center",
        paddingHorizontal: 11,
        borderRadius: 8,
        borderWidth: 1,
        borderColor,
        backgroundColor: bg,
        marginRight: 6,
        marginTop: 6,
        opacity: disabled ? 0.48 : pressed ? 0.72 : 1,
      })}
    >
      <Text
        accessible={false}
        style={{
          color: fg,
          fontSize: 12,
          fontWeight: tone === "subtle" ? "600" : "700",
        }}
      >
        {label}
      </Text>
    </Pressable>
  );
}

function isDuplicateSourceTimestamp(
  sourceTimestamp: string | null | undefined,
  visibleTimingLabel: string | null | undefined,
): boolean {
  const src = (sourceTimestamp ?? "").trim().toLowerCase();
  const vis = (visibleTimingLabel ?? "").trim().toLowerCase();
  if (!src || !vis) return false;
  if (src === vis) return true;
  const waitMatch = /(?:^|·\s*)waiting\s+(now|<1m|\d+[mhd])$/.exec(vis);
  if (!waitMatch) return false;
  const waitDur = waitMatch[1];
  return waitDur === "now" || waitDur === "<1m" ? src === "now" : src === `${waitDur} ago`;
}

function SourceOfTruthBox({
  source,
  cardPrUrl,
  visibleTimingLabel,
  c,
  onOpenUrl,
}: {
  source: CatchupSourceContext;
  cardPrUrl: string | null;
  visibleTimingLabel?: string | null;
  c: Colors;
  onOpenUrl: (url: string) => void;
}) {
  const dedupedTimestamp =
    source.timestamp && !isDuplicateSourceTimestamp(source.timestamp, visibleTimingLabel)
      ? source.timestamp
      : null;
  const meta = [source.label, source.author, dedupedTimestamp].filter(Boolean).join(" · ");
  const showSourceLink = Boolean(source.url && source.url !== cardPrUrl);
  return (
    <View
      testID="gk-catchup-source-of-truth"
      style={{
        backgroundColor: c.surface2,
        borderRadius: 8,
        borderWidth: 1,
        borderColor: c.border,
        borderLeftWidth: 3,
        borderLeftColor: c.foregroundMuted,
        paddingHorizontal: 9,
        paddingVertical: 7,
        marginTop: 6,
      }}
    >
      <View
        style={{
          flexDirection: "row",
          flexWrap: "wrap",
          alignItems: "center",
          justifyContent: "space-between",
          marginBottom: 3,
        }}
      >
        <Text
          numberOfLines={1}
          style={{
            color: c.foregroundMuted,
            fontSize: 10.5,
            fontWeight: "700",
            flexShrink: 1,
            minWidth: 0,
          }}
        >
          {meta}
        </Text>
      </View>
      <Text
        numberOfLines={3}
        style={{
          color: c.foreground,
          fontSize: 12,
          lineHeight: 16.5,
          opacity: 0.92,
        }}
      >
        {source.excerpt}
      </Text>
      {showSourceLink && source.url && (
        <View style={{ flexDirection: "row", flexWrap: "wrap", marginTop: 2 }}>
          <CardButton
            label="Source ↗"
            tone="subtle"
            c={c}
            a11y={`Open source for ${source.label}`}
            onPress={() => onOpenUrl(source.url!)}
          />
        </View>
      )}
    </View>
  );
}

function CatchupBlockList({
  blocks,
  card,
  busy,
  caps,
  c,
  onOpen,
  onOpenInbox,
  onOpenUrl,
}: {
  blocks: readonly CatchupBlock[];
  card: Card;
  busy: boolean;
  caps: { canOpenThread: boolean; canOpenInbox: boolean; canOpenUrl: boolean };
  c: Colors;
  onOpen: (card: Card) => void;
  onOpenInbox?: () => void;
  onOpenUrl: (url: string) => void;
}) {
  if (blocks.length === 0) return null;
  let openThreadRendered = false;
  let openInboxRendered = false;
  return (
    <View testID="gk-catchup-blocks" style={{ marginTop: 6 }}>
      {blocks.map((block) => {
        if (block.type === "show") {
          return (
            <View
              key={`${block.id}@${block.revision}`}
              testID={`gk-catchup-show-${block.id}`}
              style={{
                backgroundColor: c.surface2,
                borderRadius: 8,
                borderWidth: 1,
                borderColor: c.border,
                paddingHorizontal: 9,
                paddingVertical: 6,
                marginBottom: 5,
              }}
            >
              {!!block.title && (
                <Text
                  numberOfLines={1}
                  style={{
                    color: c.foregroundMuted,
                    fontSize: 10.5,
                    fontWeight: "700",
                    marginBottom: 3,
                  }}
                >
                  {block.title}
                </Text>
              )}
              {block.rows.map((row, idx) => (
                <View
                  key={`${block.id}-r${idx}`}
                  style={{
                    flexDirection: "row",
                    flexWrap: "wrap",
                    alignItems: "center",
                    justifyContent: "space-between",
                    paddingVertical: 1.5,
                  }}
                >
                  <Text
                    numberOfLines={1}
                    style={{
                      color: c.foregroundMuted,
                      fontSize: 11,
                      fontWeight: "600",
                      marginRight: 8,
                      flexShrink: 1,
                      minWidth: 0,
                    }}
                  >
                    {row.label}
                  </Text>
                  <Text
                    numberOfLines={1}
                    style={{
                      color: row.tone ? toneColor(row.tone, c) : c.foreground,
                      fontSize: 11.5,
                      fontWeight: "700",
                      flexShrink: 1,
                      minWidth: 0,
                    }}
                  >
                    {row.value}
                  </Text>
                </View>
              ))}
            </View>
          );
        }

        if (block.type === "ask") {
          const askTarget = resolveAskBlockActionTarget(block, caps);
          let onAskPress: (() => void) | null = null;
          let a11y = `${block.actionLabel} for ${card.title}`;
          if (askTarget === "open_thread" && !openThreadRendered) {
            openThreadRendered = true;
            onAskPress = () => onOpen(card);
          } else if (askTarget === "open_inbox" && onOpenInbox && !openInboxRendered) {
            openInboxRendered = true;
            a11y = `Open Mentions for ${card.title}`;
            onAskPress = onOpenInbox;
          }
          return (
            <View
              key={`${block.id}@${block.revision}`}
              testID={`gk-catchup-ask-${block.id}`}
              style={{
                backgroundColor: c.surface2,
                borderRadius: 8,
                borderWidth: 1,
                borderColor: block.tone === "warning" ? c.statusWarning : c.accent,
                paddingHorizontal: 9,
                paddingVertical: 7,
                marginBottom: 5,
              }}
            >
              <Text
                numberOfLines={3}
                style={{ color: c.foreground, fontSize: 12, lineHeight: 16.5, fontWeight: "600" }}
              >
                {block.prompt}
              </Text>
              {onAskPress && (
                <View style={{ flexDirection: "row", flexWrap: "wrap", marginTop: 2 }}>
                  <CardButton
                    label={block.actionLabel}
                    tone={block.tone ?? "primary"}
                    disabled={busy && askTarget === "open_thread"}
                    c={c}
                    a11y={a11y}
                    onPress={onAskPress}
                  />
                </View>
              )}
            </View>
          );
        }

        const unstickTarget = resolveUnstickBlockActionTarget(block, caps);
        let onUnstickPress: (() => void) | null = null;
        let a11y = `${block.actionLabel} for ${card.title}`;
        if (unstickTarget === "open_url" && block.url) {
          onUnstickPress = () => onOpenUrl(block.url!);
        } else if (unstickTarget === "open_thread" && !openThreadRendered) {
          openThreadRendered = true;
          onUnstickPress = () => onOpen(card);
        } else if (unstickTarget === "open_inbox" && onOpenInbox && !openInboxRendered) {
          openInboxRendered = true;
          a11y = `Open Mentions for ${card.title}`;
          onUnstickPress = onOpenInbox;
        }
        return (
          <View
            key={`${block.id}@${block.revision}`}
            testID={`gk-catchup-unstick-${block.id}`}
            style={{
              backgroundColor: c.surface2,
              borderRadius: 8,
              borderWidth: 1,
              borderColor: c.statusWarning,
              paddingHorizontal: 9,
              paddingVertical: 7,
              marginBottom: 5,
            }}
          >
            <Text
              numberOfLines={3}
              style={{ color: c.foreground, fontSize: 12, lineHeight: 16.5, fontWeight: "600" }}
            >
              {block.prompt}
            </Text>
            {onUnstickPress && (
              <View style={{ flexDirection: "row", flexWrap: "wrap", marginTop: 2 }}>
                <CardButton
                  label={block.actionLabel}
                  tone="warning"
                  disabled={busy && unstickTarget === "open_thread"}
                  c={c}
                  a11y={a11y}
                  onPress={onUnstickPress}
                />
              </View>
            )}
          </View>
        );
      })}
    </View>
  );
}

function CatchupCardView({
  card,
  nowMs,
  compact,
  showContainer,
  busyKeys,
  catchupUnavailable,
  runOpener,
  c,
  onOpen,
  onOpenInbox,
  onCheck,
  onUncheck,
  onOpenUrl,
}: {
  card: Card;
  nowMs: number;
  compact: boolean;
  showContainer: boolean;
  busyKeys: ReadonlySet<string>;
  catchupUnavailable: boolean;
  runOpener?: BoardRunOpener | null;
  c: Colors;
  onOpen: (card: Card) => void;
  onOpenInbox?: () => void;
  onCheck: (card: Card) => void;
  onUncheck: (card: Card) => void;
  onOpenUrl: (url: string) => void;
}) {
  const accent = toneColor(card.statusTone, c);
  const timing = deriveCardTiming(card, nowMs);
  const timingLabel = timing.label ?? card.ageText;
  const timingColor =
    timing.agingTier === "overdue"
      ? c.statusDanger
      : timing.agingTier === "warming" || timing.agingTier === "stalled"
        ? c.statusWarning
        : c.foregroundMuted;
  const cardBorderColor =
    timing.agingTier === "overdue"
      ? c.statusDanger
      : timing.agingTier === "warming" || timing.agingTier === "stalled"
        ? c.statusWarning
        : c.border;
  const borderLeftColor =
    card.bucket === "needs_you"
      ? accent
      : card.bucket === "ready_to_check"
        ? c.statusWarning
        : card.bucket === "in_progress"
          ? timing.isStalled
            ? c.statusWarning
            : c.accent
          : c.statusSuccess;
  const busy = busyKeys.has(card.key);
  const actorColor =
    card.actor?.kind === "persona" && card.actor.ownerPubkey
      ? personColor(card.actor.ownerPubkey, c)
      : c.foreground;
  const sourceOfTruth = sanitizeCatchupSourceContext(card.sourceOfTruth);
  const blocks = sanitizeCatchupBlocks(card.blocks);
  const hasBlocking = hasBlockingBlock(blocks);
  const allowCheck = card.canCheck && !hasBlocking;
  const canOpenThread = Boolean(card.channel && card.root && card.openable);
  const canOpenInbox = Boolean(card.routeToInbox && onOpenInbox);
  const actionCaps = {
    canOpenThread,
    canOpenInbox,
    canOpenUrl: true,
  };
  const { handlesOpenThread, handlesOpenInbox } = resolveBlockActionOwnership(blocks, actionCaps);

  return (
    <View
      testID={`gk-catchup-card-${card.key}`}
      style={{
        backgroundColor: c.surface1,
        borderRadius: 10,
        borderWidth: 1,
        borderColor: cardBorderColor,
        borderLeftWidth: 4,
        borderLeftColor,
        padding: compact ? 12 : 11,
        marginBottom: 8,
      }}
    >
      {/* Row 1: Unseen dot + Persona/Station + Channel/Project + Process-vs-Wait Timing */}
      <View
        style={{
          flexDirection: "row",
          flexWrap: "wrap",
          alignItems: "center",
          justifyContent: "space-between",
          marginBottom: 4,
        }}
      >
        <View
          style={{
            flexDirection: "row",
            flexWrap: "wrap",
            alignItems: "center",
            flexShrink: 1,
            marginRight: 6,
          }}
        >
          {card.unseen && (
            <Text
              accessibilityLabel="Unseen update"
              style={{ color: borderLeftColor, fontSize: 11, fontWeight: "800", marginRight: 5 }}
            >
              ●
            </Text>
          )}
          {card.actor && (
            <View
              style={{
                backgroundColor: card.actor.kind === "persona" ? c.surface2 : "transparent",
                borderWidth: card.actor.kind === "persona" ? 1 : 0,
                borderColor: c.border,
                borderRadius: 6,
                paddingHorizontal: card.actor.kind === "persona" ? 6 : 0,
                paddingVertical: card.actor.kind === "persona" ? 1 : 0,
                marginRight: 6,
              }}
            >
              <Text
                numberOfLines={1}
                style={{
                  color: actorColor,
                  fontSize: 11.5,
                  fontWeight: "700",
                }}
              >
                {[card.actor.name, card.actor.role, card.actor.badge].filter(Boolean).join(" · ")}
              </Text>
            </View>
          )}
          {showContainer && (
            <Text
              numberOfLines={1}
              style={{ color: c.foregroundMuted, fontSize: 11.5, fontWeight: "600", marginRight: 6 }}
            >
              {card.containerLabel}
            </Text>
          )}
          {!!card.context && (
            <Text numberOfLines={1} style={{ color: c.foregroundMuted, fontSize: 11 }}>
              {card.context}
            </Text>
          )}
        </View>
        {!!timingLabel && (
          <Text
            testID="gk-catchup-card-timing"
            style={{
              color: timingColor,
              fontSize: 11,
              fontWeight:
                timing.agingTier === "overdue" ||
                timing.agingTier === "warming" ||
                timing.agingTier === "stalled"
                  ? "700"
                  : "500",
              fontVariant: ["tabular-nums"],
            }}
          >
            {timingLabel}
          </Text>
        )}
      </View>

      {/* Row 2: Title */}
      <Text
        numberOfLines={2}
        style={{
          color: c.foreground,
          fontSize: compact ? 14.5 : 13.5,
          fontWeight: "700",
          lineHeight: compact ? 19 : 18,
        }}
      >
        {card.title}
      </Text>

      {/* Row 3: Structured status */}
      <Text
        numberOfLines={1}
        style={{ color: accent, fontSize: 11.5, fontWeight: "700", marginTop: 4 }}
      >
        {card.newResult ? "New result · " : ""}{card.statusLine}
      </Text>

      {/* Optional 2px Value-Stream hairline bar only when human wait exceeds explicit work duration */}
      {timing.waitRatio !== null && (
        <View
          testID="gk-catchup-timing-bar"
          accessible={false}
          style={{
            flexDirection: "row",
            height: 2,
            borderRadius: 1,
            overflow: "hidden",
            backgroundColor: c.surface2,
            marginTop: 5,
          }}
        >
          <View
            style={{
              flex: Math.max(0.05, 1 - timing.waitRatio),
              backgroundColor: c.accent,
            }}
          />
          <View
            style={{
              flex: Math.max(0.05, timing.waitRatio),
              backgroundColor: timing.agingTier === "overdue" ? c.statusDanger : c.statusWarning,
            }}
          />
        </View>
      )}

      {/* Row 4: Inline Source of Truth OR 1-2 line delta / receipt */}
      {sourceOfTruth ? (
        <SourceOfTruthBox
          source={sourceOfTruth}
          cardPrUrl={card.prUrl}
          visibleTimingLabel={timingLabel}
          c={c}
          onOpenUrl={onOpenUrl}
        />
      ) : (
        !!card.receipt && (
          <Text
            numberOfLines={2}
            style={{
              color: card.bucket === "done_today" ? c.foregroundMuted : c.foreground,
              fontSize: 12.5,
              lineHeight: 17,
              marginTop: 4,
            }}
          >
            {card.receipt}
          </Text>
        )
      )}

      {/* Typed visual blocks: Show / Ask (max 1) / Unstick */}
      {blocks.length > 0 && (
        <CatchupBlockList
          blocks={blocks}
          card={card}
          busy={busy}
          caps={actionCaps}
          c={c}
          onOpen={onOpen}
          onOpenInbox={onOpenInbox}
          onOpenUrl={onOpenUrl}
        />
      )}

      {/* Row 5: Thumb actions */}
      <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", marginTop: 2 }}>
        {canOpenThread && !handlesOpenThread && (
          <CardButton
            label={card.bucket === "needs_you" ? "Open thread" : "Open"}
            tone={card.bucket === "needs_you" ? "primary" : "subtle"}
            disabled={busy}
            c={c}
            a11y={`Open thread for ${card.title}`}
            onPress={() => onOpen(card)}
          />
        )}
        {canOpenInbox && !handlesOpenInbox && (
          <CardButton
            label="Open Mentions"
            tone="primary"
            c={c}
            a11y={`Open Mentions for ${card.title}`}
            onPress={onOpenInbox!}
          />
        )}
        {allowCheck && (
          <CardButton
            label={busy ? "Saving…" : "✓ Checked"}
            tone="success"
            disabled={busy || catchupUnavailable}
            c={c}
            a11y={`Mark ${card.title} checked`}
            onPress={() => onCheck(card)}
          />
        )}
        {card.bucket === "done_today" && card.checkedAtMs !== null && (
          <CardButton
            label={busy ? "Saving…" : "Reopen"}
            tone="subtle"
            disabled={busy || catchupUnavailable}
            c={c}
            a11y={`Move ${card.title} back to Ready to check`}
            onPress={() => onUncheck(card)}
          />
        )}
        {runOpener && (
          <CardButton
            label={runOpener.checking ? "Checking…" : "Open run ↗"}
            tone="subtle"
            disabled={runOpener.checking}
            c={c}
            a11y={
              runOpener.checking
                ? `Checking run access for ${card.title}`
                : `Open linked run for ${card.title}`
            }
            onPress={() => runOpener.open()}
          />
        )}
        {card.prUrl && (
          <CardButton
            label="PR ↗"
            tone="subtle"
            c={c}
            a11y={`Open pull request for ${card.title}`}
            onPress={() => onOpenUrl(card.prUrl!)}
          />
        )}
      </View>
    </View>
  );
}

function CardList({ cards, c, render }: {
  cards: readonly Card[];
  c: Colors;
  render: (card: Card) => React.ReactNode;
}) {
  const [expanded, setExpanded] = useState(false);
  const team = cards.filter(card => card.teamActivity);
  return (
    <>
      {cards.filter(card => !card.teamActivity).map(render)}
      {team.length > 0 && (
        <Pressable
          accessibilityRole="button"
          accessibilityLabel={`Team activity, ${team.length} ${team.length === 1 ? "thread" : "threads"}`}
          accessibilityState={{ expanded }}
          onPress={() => setExpanded(value => !value)}
          style={{ minHeight: 44, justifyContent: "center", paddingHorizontal: 6 }}
        >
          <Text style={{ color: c.foreground, fontWeight: "600" }}>
            {expanded ? "▾" : "▸"} Team activity ({team.length})
          </Text>
        </Pressable>
      )}
      {expanded && team.map(render)}
    </>
  );
}

function DesktopColumns({
  buckets,
  lane,
  nowMs,
  showContainer,
  busyKeys,
  catchupUnavailable,
  runOpeners,
  c,
  onOpen,
  onOpenInbox,
  onCheck,
  onUncheck,
  onOpenUrl,
}: {
  buckets: readonly Bucket[];
  lane: Lane;
  nowMs: number;
  showContainer: boolean;
  busyKeys: ReadonlySet<string>;
  catchupUnavailable: boolean;
  runOpeners: ReadonlyMap<string, BoardRunOpener>;
  c: Colors;
  onOpen: (card: Card) => void;
  onOpenInbox?: () => void;
  onCheck: (card: Card) => void;
  onUncheck: (card: Card) => void;
  onOpenUrl: (url: string) => void;
}) {
  return (
    <View style={{ flexDirection: "row", alignItems: "flex-start" }}>
      {buckets.map((bucket, idx) => {
        const meta = BUCKET_META[bucket];
        const items = lane.byBucket[bucket];
        const tone = toneColor(meta.tone, c);
        return (
          <View
            key={bucket}
            style={{
              flex: 1,
              minWidth: 0,
              marginLeft: idx === 0 ? 0 : 10,
              backgroundColor: c.surface0,
              borderRadius: 10,
              borderWidth: 1,
              borderColor: c.border,
              padding: 8,
            }}
          >
            <View
              style={{
                flexDirection: "row",
                alignItems: "center",
                justifyContent: "space-between",
                paddingHorizontal: 4,
                paddingBottom: 8,
                marginBottom: 6,
                borderBottomWidth: 2,
                borderBottomColor: tone,
              }}
            >
              <Text
                accessibilityRole="header"
                style={{ color: c.foreground, fontSize: 12, fontWeight: "800", letterSpacing: 0.4 }}
              >
                {meta.label.toUpperCase()}
              </Text>
              <Text
                style={{
                  color: items.length > 0 ? tone : c.foregroundMuted,
                  fontSize: 12,
                  fontWeight: "800",
                  fontVariant: ["tabular-nums"],
                }}
              >
                {items.length}
              </Text>
            </View>
            {items.length === 0 ? (
              <Text style={{ color: c.foregroundMuted, fontSize: 12, padding: 6 }}>
                {meta.emptyText}
              </Text>
            ) : (
              <CardList cards={items} c={c} render={(card) => (
                <CatchupCardView
                  key={card.key}
                  card={card}
                  nowMs={nowMs}
                  compact={false}
                  showContainer={showContainer}
                  busyKeys={busyKeys}
                  catchupUnavailable={catchupUnavailable}
                  runOpener={
                    card.channel && card.root
                      ? runOpeners.get(normalizedThreadKey(card.channel, card.root)) ?? null
                      : null
                  }
                  c={c}
                  onOpen={onOpen}
                  onOpenInbox={onOpenInbox}
                  onCheck={onCheck}
                  onUncheck={onUncheck}
                  onOpenUrl={onOpenUrl}
                />
              )} />
            )}
          </View>
        );
      })}
    </View>
  );
}

export function contributeCatchupBoard(
  client: PluginClientContext,
  useActivity: () => ActivitySnapshot | null,
  useInbox: () => InboxSnapshot | null,
  useBoardLinkedRuns: UseBoardLinkedRuns = useNoLinkedRuns,
) {
  const store = createBoardClientStore(client);
  const useBoardStore = () => useSyncExternalStore(store.subscribe, store.getSnapshot);

  function BoardSidebar({ openScreen, currentScreen, host }: PluginSidebarItemProps) {
    const activity = useActivity();
    const inbox = useInbox();
    const nowSecs = useNowSecs();
    const state = useBoardStore();
    const { linkedBindings } = useBoardLinkedRuns(host?.id ?? "");
    const model = useMemo(
      () =>
        buildGhostKitchenCatchupBoard({
          activity,
          inbox,
          linkedBindings,
          orderUp: state.effective?.orderUp ?? null,
          catchupState: state.effective,
          nowMs: nowSecs * 1000,
        }),
      [activity, inbox, linkedBindings, state.effective, nowSecs],
    );
    return (
      <SidebarRow
        icon="LayoutDashboard"
        label={boardSidebarLabel(model.counts, { readyKnown: state.loaded })}
        active={currentScreen?.screenId === BOARD_SCREEN}
        onPress={() => openScreen({ screenId: BOARD_SCREEN })}
      />
    );
  }

  function CatchupBoardScreen({ theme, host, layout, navigation }: PluginScreenProps) {
    const c = theme.colors;
    const activity = useActivity();
    const inbox = useInbox();
    const nowSecs = useNowSecs();
    const state = useBoardStore();
    const { linkedBindings, runOpeners, runOpenError } = useBoardLinkedRuns(host?.id ?? "");
    const [selectedFilter, setPhoneFilter] = useState<PhoneFilter>("catchup");
    const [userGroupBy, setUserGroupBy] = useState<GroupBy | null>(null);
    const [showEngineering, setShowEngineering] = useState(false);
    const [failedExternalUrl, setFailedExternalUrl] = useState<string | null>(null);

    const model = useMemo(
      () =>
        buildGhostKitchenCatchupBoard({
          activity,
          inbox,
          linkedBindings,
          orderUp: state.effective?.orderUp ?? null,
          catchupState: state.effective,
          nowMs: nowSecs * 1000,
        }),
      [activity, inbox, linkedBindings, state.effective, nowSecs],
    );
    const normalizedOrderUpWebUrl = useMemo(
      () => normalizeOrderUpWebRoot(model.orderUpWebUrl),
      [model.orderUpWebUrl],
    );
    const engineeringDestinations = useMemo(
      () => buildEngineeringDestinations(normalizedOrderUpWebUrl),
      [normalizedOrderUpWebUrl],
    );

    const defaultGroupBy: GroupBy = layout.compact ? "priority" : "container";
    const effectiveGroupBy: GroupBy =
      userGroupBy === null
        ? defaultGroupBy
        : userGroupBy === "actor" && !model.hasPersonaActors
          ? defaultGroupBy
          : userGroupBy;

    const lanes = useMemo(
      () => groupCatchupCards(model.cards, effectiveGroupBy),
      [model.cards, effectiveGroupBy],
    );

    const catchupUnavailable = state.loadError !== null;

    const handleCheck = useCallback(
      (card: Card) => {
        if (catchupUnavailable) return;
        void store.check(card);
      },
      [catchupUnavailable],
    );

    const handleUncheck = useCallback(
      (card: Card) => {
        if (catchupUnavailable) return;
        void store.uncheck(card);
      },
      [catchupUnavailable],
    );

    const handleRetryState = useCallback(() => {
      void store.refresh();
    }, []);

    const handleOpen = useCallback(
      (card: Card) => {
        void store.openThread(card, navigation);
      },
      [navigation],
    );

    const handleOpenInbox = useCallback(() => {
      if (typeof client.openScreen === "function") {
        client.openScreen({ screenId: INBOX_SCREEN });
      }
    }, []);
    const canOpenInbox = typeof client.openScreen === "function";

    const openUrl = useCallback((url: string) => {
      const safe = sanitizeLinkForDisplay(url);
      if (!safe) return;
      setFailedExternalUrl(null);
      void openExternalUrl(safe).catch(() => {
        setFailedExternalUrl(safe);
      });
    }, []);

    const groupChoices: ReadonlyArray<{ readonly id: GroupBy; readonly label: string }> = [
      { id: "priority", label: layout.compact ? "Priority" : "Flat" },
      { id: "container", label: "By channel" },
      ...(model.hasPersonaActors ? [{ id: "actor" as const, label: "By persona" }] : []),
    ];

    const phoneFilter = selectedFilter === "ready_to_check" && !model.buckets.includes(selectedFilter)
      ? "catchup" : selectedFilter;
    const phonePills: ReadonlyArray<{
      readonly id: PhoneFilter;
      readonly label: string;
      readonly count: number;
      readonly tone: string;
    }> = [
      { id: "catchup", label: "Catch up", count: model.catchupCount, tone: "accent" },
      ...model.buckets.map((id) => ({
        id, label: BUCKET_META[id].shortLabel, count: model.counts[id], tone: BUCKET_META[id].tone,
      })),
    ];

    const pad = layout.compact ? 14 : 24;
    const inboxHealth: "loading" | "error" | "stale" | "live" = !inbox
      ? "loading"
      : Boolean(inbox.error)
        ? "error"
        : inbox.status === "live"
          ? "live"
          : "stale";
    const combinedHealth: "loading" | "error" | "stale" | "live" =
      model.feedHealth === "error" ||
      inboxHealth === "error" ||
      Boolean(state.error) ||
      state.loadError !== null
        ? "error"
        : model.feedHealth === "stale" || inboxHealth === "stale"
          ? "stale"
          : model.feedHealth === "loading" || inboxHealth === "loading" || !state.loaded
            ? "loading"
            : "live";
    const verifiedEmpty = model.cards.length === 0 && combinedHealth === "live";

    const andonPulse = useMemo(() => {
      const parts: string[] = [];
      if (model.stoppedCount > 0) parts.push(`${model.stoppedCount} stopped`);
      if (model.stalledActiveCount > 0) parts.push(`${model.stalledActiveCount} quiet >20m`);
      if (model.oldestWaiting) {
        parts.push(`oldest waiting ${formatDurationCompact(model.oldestWaiting.waitMs)}`);
      } else if (model.waitingCount > 0 && model.stoppedCount === 0) {
        if (model.counts.needs_you > 0 && model.counts.ready_to_check === 0) {
          parts.push(`${model.counts.needs_you} needs you`);
        } else if (model.counts.ready_to_check > 0 && model.counts.needs_you === 0) {
          parts.push(`${model.counts.ready_to_check} ready to check`);
        } else {
          parts.push(`${model.waitingCount} waiting`);
        }
      }
      if (parts.length > 0) {
        const needsYouAged =
          typeof model.oldestNeedsYouWaitMs === "number" &&
          model.oldestNeedsYouWaitMs >= CATCHUP_AGING_THRESHOLDS.needsYouWarmingMs;
        const readyAged =
          typeof model.oldestReadyWaitMs === "number" &&
          model.oldestReadyWaitMs >= CATCHUP_AGING_THRESHOLDS.readyWarmingMs;
        const tone =
          model.stoppedCount > 0
            ? c.statusDanger
            : model.stalledActiveCount > 0 || needsYouAged || readyAged
              ? c.statusWarning
              : c.foregroundMuted;
        const abnormal =
          model.stoppedCount > 0 ||
          model.stalledActiveCount > 0 ||
          needsYouAged ||
          readyAged;
        return { text: parts.join(" · "), color: tone, abnormal };
      }
      if (model.counts.in_progress > 0) {
        return {
          text: `${model.counts.in_progress} in progress`,
          color: c.foregroundMuted,
          abnormal: false,
        };
      }
      if (
        combinedHealth === "live" &&
        state.loaded &&
        model.waitingCount === 0 &&
        model.counts.done_today > 0
      ) {
        // Neutral done count (never "All checked"): ordinary completions can be uncheckable
        // and `New result` cards may remain unseen.
        return {
          text: `${model.counts.done_today} done today`,
          color: c.foregroundMuted,
          abnormal: false,
        };
      }
      return { text: null as string | null, color: c.foregroundMuted, abnormal: false };
    }, [
      combinedHealth,
      state.loaded,
      model.stoppedCount,
      model.waitingCount,
      model.stalledActiveCount,
      model.oldestWaiting,
      model.oldestNeedsYouWaitMs,
      model.oldestReadyWaitMs,
      model.counts.needs_you,
      model.counts.ready_to_check,
      model.counts.in_progress,
      model.counts.done_today,
      c.statusDanger,
      c.statusWarning,
      c.foregroundMuted,
    ]);

    return (
      <ScrollView
        style={{ flex: 1, backgroundColor: c.surface0 }}
        contentContainerStyle={{ padding: pad, paddingBottom: 56 }}
      >
        <View style={{ width: "100%", maxWidth: layout.compact ? 900 : 1360, alignSelf: "center" }}>
          <View
            style={{
              flexDirection: "row",
              flexWrap: "wrap",
              alignItems: "center",
              justifyContent: "space-between",
              marginBottom: 10,
              paddingBottom: 10,
              borderBottomWidth: 1,
              borderBottomColor: c.border,
            }}
          >
            <View style={{ flexDirection: "row", alignItems: "center", flexShrink: 1 }}>
              <Text
                accessibilityRole="header"
                style={{ color: c.foreground, fontSize: layout.compact ? 20 : 23, fontWeight: "800" }}
              >
                Board
              </Text>
              {model.orderUpReachable && (
                <Text style={{ color: c.foregroundMuted, fontSize: 12, marginLeft: 10 }}>
                  Ghost Kitchen + Order Up
                </Text>
              )}
            </View>

            {model.orderUpReachable && (
              <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center" }}>
                <Pressable
                  accessibilityRole="button"
                  accessibilityState={{ expanded: showEngineering }}
                  onPress={() => setShowEngineering((prev) => !prev)}
                  style={({ pressed }) => ({
                    minHeight: 44,
                    justifyContent: "center",
                    paddingHorizontal: 11,
                    borderRadius: 8,
                    borderWidth: 1,
                    borderColor: showEngineering ? c.accent : c.border,
                    backgroundColor: showEngineering ? c.surface2 : c.surface1,
                    marginRight: 6,
                    opacity: pressed ? 0.72 : 1,
                  })}
                >
                  <Text style={{ color: c.foreground, fontSize: 12, fontWeight: "700" }}>
                    {showEngineering ? "▾ Engineering" : "▸ Engineering"}
                  </Text>
                </Pressable>
                {normalizedOrderUpWebUrl && (
                  <Pressable
                    accessibilityRole="link"
                    accessibilityLabel="Open Order Up engineering dashboard"
                    onPress={() => openUrl(normalizedOrderUpWebUrl)}
                    style={({ pressed }) => ({
                      minHeight: 44,
                      justifyContent: "center",
                      paddingHorizontal: 11,
                      borderRadius: 8,
                      borderWidth: 1,
                      borderColor: c.border,
                      opacity: pressed ? 0.72 : 1,
                    })}
                  >
                    <Text style={{ color: c.accent, fontSize: 12, fontWeight: "600" }}>
                      Order Up ↗
                    </Text>
                  </Pressable>
                )}
              </View>
            )}
          </View>

          {showEngineering && model.orderUpReachable && (
            <View
              testID="gk-engineering-drilldown"
              style={{
                backgroundColor: c.surface1,
                borderRadius: 10,
                borderWidth: 1,
                borderColor: c.border,
                padding: 12,
                marginBottom: 12,
              }}
            >
              <Text style={{ color: c.foreground, fontSize: 13.5, fontWeight: "700" }}>
                Order Up Engineering
                {model.orderUpSummary?.hostAlias ? ` · ${model.orderUpSummary.hostAlias}` : ""}
              </Text>
              <Text style={{ color: c.foregroundMuted, fontSize: 12.5, marginTop: 4 }}>
                {model.orderUpSummary === null
                  ? "Engineering summary unavailable. Open order up directly for Builder, Health, Evals, and Providers."
                  : model.orderUpSummary.needsYouCount > 0
                    ? `${model.orderUpSummary.needsYouCount} engineering ${model.orderUpSummary.needsYouCount === 1 ? "item needs" : "items need"} attention.`
                    : "0 engineering items need attention. Open order up for Builder, Health, Evals, and Providers."}
              </Text>
              {engineeringDestinations.length > 0 ? (
                <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center", marginTop: 6 }}>
                  {engineeringDestinations.map((dest) => (
                    <CardButton
                      key={dest.id}
                      label={`${dest.label} ↗`}
                      tone="subtle"
                      c={c}
                      a11y={`Open Order Up ${dest.label}`}
                      onPress={() => openUrl(dest.url)}
                    />
                  ))}
                </View>
              ) : (
                <Text style={{ color: c.foregroundMuted, fontSize: 12, marginTop: 6 }}>
                  No external Order Up web URL is configured on this host. Open order up from the Paseo sidebar for Builder, Health, Evals, Providers, and Fleet.
                </Text>
              )}
              {model.orderUpSummary?.fleetEnabled && (
                <Text style={{ color: c.foregroundMuted, fontSize: 12, marginTop: 6 }}>
                  Fleet is available in the standalone order up plugin in the Paseo sidebar.
                </Text>
              )}
              {model.orderUpSummary?.expediter && (() => {
                const expediter = model.orderUpSummary.expediter;
                const metricParts: string[] = [];
                if (!expediter.corrupt) {
                  if (expediter.driveCounts) {
                    metricParts.push(
                      `${expediter.driveCounts.driving} driving · ${expediter.driveCounts.waitingExternal} waiting · ${expediter.driveCounts.needsOwner} need attention · ${expediter.driveCounts.parked} parked`,
                    );
                  }
                  if (expediter.pendingProposalsCount > 0) {
                    const noun = expediter.pendingProposalsCount === 1 ? "proposal" : "proposals";
                    metricParts.push(
                      expediter.mode === "shadow"
                        ? `${expediter.pendingProposalsCount} shadow ${noun}`
                        : `${expediter.pendingProposalsCount} pending ${noun}`,
                    );
                  }
                }
                return (
                  <View
                    testID="gk-engineering-expediter"
                    style={{
                      marginTop: 8,
                      paddingTop: 8,
                      borderTopWidth: 1,
                      borderTopColor: c.border,
                    }}
                  >
                    <Text
                      style={{
                        color: expediter.corrupt ? c.statusWarning : c.foreground,
                        fontSize: 12.5,
                        fontWeight: "700",
                      }}
                    >
                      {expediter.corrupt
                        ? "Order Up Expediter · corrupt ledger"
                        : `Order Up Expediter (${expediter.mode})`}
                    </Text>
                    <Text style={{ color: c.foregroundMuted, fontSize: 11.5, marginTop: 2 }}>
                      {EXPEDITER_SCOPE_LINE}
                    </Text>
                    {metricParts.length > 0 && (
                      <Text
                        style={{
                          color: c.foregroundMuted,
                          fontSize: 12,
                          marginTop: 4,
                          fontVariant: ["tabular-nums"],
                        }}
                      >
                        {metricParts.join(" · ")}
                      </Text>
                    )}
                  </View>
                );
              })()}
            </View>
          )}

          {failedExternalUrl && (
            <Text
              selectable
              accessibilityRole="alert"
              accessibilityLiveRegion="polite"
              style={{ color: c.statusWarning, fontSize: 12.5, marginBottom: 8 }}
            >
              Could not open link. Copy URL: {failedExternalUrl}
            </Text>
          )}

          {runOpenError && (
            <Text
              accessibilityRole="alert"
              accessibilityLiveRegion="polite"
              style={{ color: c.statusWarning, fontSize: 12.5, marginBottom: 8 }}
            >
              {runOpenError}
            </Text>
          )}

          {state.loadError !== null && (
            <View
              testID="gk-catchup-error-banner"
              style={{
                flexDirection: "row",
                flexWrap: "wrap",
                alignItems: "center",
                justifyContent: "space-between",
                backgroundColor: c.surface1,
                borderRadius: 8,
                borderWidth: 1,
                borderColor: c.statusWarning,
                paddingHorizontal: 10,
                paddingVertical: 6,
                marginBottom: 8,
              }}
            >
              <Text
                accessibilityRole="alert"
                style={{
                  color: c.statusWarning,
                  fontSize: 12.5,
                  flexShrink: 1,
                  marginRight: 8,
                }}
              >
                {state.loadError}
              </Text>
              <Pressable
                accessibilityRole="button"
                accessibilityLabel="Retry loading catch-up state"
                onPress={handleRetryState}
                style={({ pressed }) => ({
                  minHeight: 44,
                  minWidth: 44,
                  justifyContent: "center",
                  alignItems: "center",
                  paddingHorizontal: 10,
                  borderRadius: 8,
                  borderWidth: 1,
                  borderColor: c.statusWarning,
                  opacity: pressed ? 0.72 : 1,
                })}
              >
                <Text style={{ color: c.statusWarning, fontSize: 12, fontWeight: "700" }}>
                  Retry
                </Text>
              </Pressable>
            </View>
          )}

          {state.error && (
            <Text accessibilityRole="alert" style={{ color: c.statusWarning, fontSize: 12.5, marginBottom: 8 }}>
              {state.error}
            </Text>
          )}

          {/* Filter & Swim-lane controls */}
          <View
            style={{
              flexDirection: "row",
              flexWrap: "wrap",
              alignItems: "center",
              justifyContent: "space-between",
              marginBottom: 10,
            }}
          >
            {layout.compact ? (
              <View style={{ flexShrink: 1 }}>
                <View accessibilityRole="tablist" style={{ flexDirection: "row", flexWrap: "wrap" }}>
                  {phonePills.map((pill) => {
                    const selected = phoneFilter === pill.id;
                    return (
                      <Pressable
                        key={pill.id}
                        accessibilityRole="tab"
                        accessibilityState={{ selected }}
                        accessibilityLabel={`${pill.label}, ${pill.count}`}
                        onPress={() => setPhoneFilter(pill.id)}
                        style={({ pressed }) => ({
                          minHeight: 44,
                          justifyContent: "center",
                          paddingHorizontal: 11,
                          borderRadius: 8,
                          borderWidth: 1,
                          borderColor: selected ? c.accent : c.border,
                          backgroundColor: selected ? c.surface2 : c.surface1,
                          marginRight: 6,
                          marginBottom: 6,
                          opacity: pressed ? 0.72 : 1,
                        })}
                      >
                        <Text
                          accessible={false}
                          style={{
                            color: selected ? c.foreground : c.foregroundMuted,
                            fontSize: 12.5,
                            fontWeight: selected ? "700" : "600",
                            fontVariant: ["tabular-nums"],
                          }}
                        >
                          {pill.label} {pill.count}
                        </Text>
                      </Pressable>
                    );
                  })}
                </View>
                {andonPulse.abnormal && andonPulse.text && (
                  <Text
                    testID="gk-catchup-mobile-pulse"
                    style={{
                      color: andonPulse.color,
                      fontSize: 11.5,
                      fontWeight: "700",
                      fontVariant: ["tabular-nums"],
                      marginBottom: 4,
                    }}
                  >
                    {andonPulse.text}
                  </Text>
                )}
              </View>
            ) : andonPulse.text ? (
              <Text
                testID="gk-catchup-andon-pulse"
                style={{
                  color: andonPulse.color,
                  fontSize: 12,
                  fontWeight: "700",
                  fontVariant: ["tabular-nums"],
                }}
              >
                {andonPulse.text}
              </Text>
            ) : (
              <View />
            )}

            <View style={{ flexDirection: "row", flexWrap: "wrap", alignItems: "center" }}>
              {groupChoices.map((choice) => {
                const selected = effectiveGroupBy === choice.id;
                return (
                  <Pressable
                    key={choice.id}
                    accessibilityRole="button"
                    accessibilityLabel={choice.label}
                    accessibilityState={{ selected }}
                    onPress={() => setUserGroupBy(choice.id)}
                    style={({ pressed }) => ({
                      minHeight: 44,
                      minWidth: 44,
                      justifyContent: "center",
                      alignItems: "center",
                      paddingHorizontal: 10,
                      borderRadius: 8,
                      borderWidth: 1,
                      borderColor: selected ? c.accent : c.border,
                      backgroundColor: selected ? c.surface2 : "transparent",
                      marginRight: 6,
                      marginBottom: 4,
                      opacity: pressed ? 0.72 : 1,
                    })}
                  >
                    <Text
                      accessible={false}
                      style={{
                        color: selected ? c.foreground : c.foregroundMuted,
                        fontSize: 12,
                        fontWeight: selected ? "700" : "500",
                      }}
                    >
                      {choice.label}
                    </Text>
                  </Pressable>
                );
              })}
            </View>
          </View>

          {model.cards.length === 0 ? (
            verifiedEmpty ? (
              <View
                style={{
                  backgroundColor: c.surface1,
                  borderRadius: 10,
                  padding: 16,
                  borderWidth: 1,
                  borderColor: c.border,
                  borderLeftWidth: 4,
                  borderLeftColor: c.statusSuccess,
                }}
              >
                <Text style={{ color: c.statusSuccess, fontSize: 15, fontWeight: "700" }}>
                  ✓ All caught up
                </Text>
                <Text style={{ color: c.foregroundMuted, fontSize: 13, marginTop: 3 }}>
                  No open requests, active work or updates today.
                </Text>
              </View>
            ) : (
              <View
                testID="gk-catchup-feed-status"
                style={{
                  backgroundColor: c.surface1,
                  borderRadius: 10,
                  padding: 16,
                  borderWidth: 1,
                  borderColor: c.border,
                  borderLeftWidth: 4,
                  borderLeftColor: combinedHealth === "loading" ? c.accent : c.statusWarning,
                }}
              >
                <Text
                  style={{
                    color: combinedHealth === "loading" ? c.foreground : c.statusWarning,
                    fontSize: 15,
                    fontWeight: "700",
                  }}
                >
                  {combinedHealth === "loading"
                    ? "Loading channel activity…"
                    : combinedHealth === "stale"
                      ? "Channel activity is stale"
                      : "Could not verify channel activity"}
                </Text>
                <Text style={{ color: c.foregroundMuted, fontSize: 13, marginTop: 3 }}>
                  {combinedHealth === "loading"
                    ? "Waiting for live activity and mentions sync before showing caught-up status."
                    : combinedHealth === "stale"
                      ? "Waiting for a fresh sync before reporting caught-up status."
                      : "Open Ghost Kitchen mentions directly or wait for the next sync."}
                </Text>
              </View>
            )
          ) : (
            lanes.map((lane) => {
              const showHeader = lane.kind !== "priority";
              const showContainer = lane.kind !== "container";
              const phoneCards =
                phoneFilter === "catchup"
                  ? model.buckets.flatMap((id) => id === "done_today" ? [] : lane.byBucket[id])
                  : lane.byBucket[phoneFilter];
              if (layout.compact && phoneCards.length === 0 && showHeader) return null;

              return (
                <View key={lane.key} style={{ marginBottom: 16 }}>
                  {showHeader && (
                    <Text
                      accessibilityRole="header"
                      style={{
                        color: c.foreground,
                        fontSize: 13.5,
                        fontWeight: "700",
                        marginBottom: 8,
                      }}
                    >
                      {lane.label}
                    </Text>
                  )}
                  {layout.compact ? (
                    <CardList cards={phoneCards} c={c} render={(card) => (
                      <CatchupCardView
                        key={card.key}
                        card={card}
                        nowMs={model.nowMs}
                        compact
                        showContainer={showContainer}
                        busyKeys={state.busyKeys}
                        catchupUnavailable={catchupUnavailable}
                        runOpener={
                          card.channel && card.root
                            ? runOpeners.get(normalizedThreadKey(card.channel, card.root)) ?? null
                            : null
                        }
                        c={c}
                        onOpen={handleOpen}
                        onOpenInbox={canOpenInbox ? handleOpenInbox : undefined}
                        onCheck={handleCheck}
                        onUncheck={handleUncheck}
                        onOpenUrl={openUrl}
                      />
                    )} />
                  ) : (
                    <DesktopColumns
                      buckets={model.buckets}
                      lane={lane}
                      nowMs={model.nowMs}
                      showContainer={showContainer}
                      busyKeys={state.busyKeys}
                      catchupUnavailable={catchupUnavailable}
                      runOpeners={runOpeners}
                      c={c}
                      onOpen={handleOpen}
                      onOpenInbox={canOpenInbox ? handleOpenInbox : undefined}
                      onCheck={handleCheck}
                      onUncheck={handleUncheck}
                      onOpenUrl={openUrl}
                    />
                  )}
                </View>
              );
            })
          )}
        </View>
      </ScrollView>
    );
  }

  const cleanups = [
    client.addScreen({ id: BOARD_SCREEN, title: "Board", Component: CatchupBoardScreen }),
    client.addSidebarHeaderItem({
      id: BOARD_SCREEN,
      title: "Board",
      Component: BoardSidebar,
    }),
    () => store.dispose(),
  ];
  return () => {
    for (const cleanup of cleanups) cleanup();
  };
}
