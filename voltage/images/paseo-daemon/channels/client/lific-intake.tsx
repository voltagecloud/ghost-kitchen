import { openExternalUrl, type PluginClientContext, type PluginComposerPillItemProps, type PluginComposerPillPopoverProps } from "@getpaseo/plugin/client";
import { ComposerPill, ScrollView, TextInput } from "@getpaseo/plugin/client/ui";
import { useEffect, useRef, useState } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import type { z } from "zod";
import { lificAccess, lificDraft, lificFixture, lificIntake, type ActivitySnapshot } from "../shared/contracts";
import { freshness } from "../shared/thread-status.mjs";
import { useRoute } from "./thread-view";
import { requestId } from "./workspace-request";

type Input = z.infer<typeof lificIntake.input>;
type Access = z.infer<typeof lificAccess.output>;
type Result = z.infer<typeof lificIntake.output>;
type Route = Pick<Input, "channel" | "root">;
const labels = {
  "create-issue": "Save to backlog",
  "create-plan": "Create plan",
  link: "Link issue or plan",
  sync: "Post update",
};

export function IntakeForm({ route, access, theme, apply, draft, retry }: {
  retry?: { input?: Input; remember(input: Input): void; forget(input: Input): void };
  draft: () => Promise<z.infer<typeof lificDraft.output>>;
  route: Route; access: Access; theme: PluginComposerPillPopoverProps["theme"]; apply: (input: Input) => Promise<Result>;
}) {
  const savedInput = retry?.input;
  const [action, select] = useState<Input["action"]>(savedInput?.action ?? (access.canCreate ? "create-issue" : "link"));
  const [title, setTitle] = useState(savedInput?.title ?? "");
  const [ref, setRef] = useState(savedInput?.ref ?? "");
  const [text, setText] = useState(savedInput?.text ?? "");
  const [category, setCategory] = useState<NonNullable<Input["category"]>>(savedInput?.category ?? "progress");
  const [pr, setPr] = useState(savedInput?.pr ?? "");
  const [advanced, setAdvanced] = useState(false);
  const [refs, setRefs] = useState<string[]>([]);
  const [drafting, setDrafting] = useState(false);
  const [pending, setPending] = useState<Input | null>(savedInput ?? null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [result, setResult] = useState<Exclude<Result, { invalidReference: true }> | null>(null);
  const running = useRef(false);
  const { colors } = theme;
  const isCreate = action?.startsWith("create-") === true;

  async function submit() {
    if (!action || running.current || !canSubmit) return;
    const input: Input = pending ?? {
      ...route, action, request: `${action}/${Math.floor(Date.now() / 1000)}/${requestId()}`,
      ...(isCreate ? { title: title.trim() } : { ref: ref.trim().toUpperCase() }),
      text: text.trim(),
      ...(action === "sync" ? { category, ...(category === "pr" ? { pr: pr.trim() } : {}) } : {}),
    };
    running.current = true;
    setBusy(true);
    retry?.remember(input);
    setPending(input);
    const clear = () => {
      retry?.forget(input);
      setPending(null);
    };
    setError("");
    try {
      const saved = await apply(input);
      if ("invalidReference" in saved) {
        if (!pending) clear();
        setError("Check the linked task.");
        return;
      }
      setResult(saved);
      clear();
    } catch (failure) {
      const message = failure instanceof Error ? failure.message.replace(/^Request failed: /, "").split(/\s+requestType=/)[0] : "";
      if (!pending && /^(?:Enter |Select |This pilot action is unavailable|Anchor the plan|Link this issue|Lific item does not belong|Lific returned a different item)/.test(message)) {
        clear();
      }
      setError(message || "Could not confirm the update.");
    } finally {
      running.current = false;
      setBusy(false);
    }
  }

  const button = (label: string, press: () => void, disabled = false, selected = false, primary = false) => (
    <Pressable key={label} accessibilityRole="button" accessibilityLabel={label}
      accessibilityState={{ disabled, selected }} disabled={disabled} onPress={press}
      style={({ pressed }) => [styles.button, {
        borderColor: primary || selected ? colors.accent : colors.border,
        opacity: disabled ? 0.5 : pressed ? 0.72 : 1,
        backgroundColor: primary ? colors.accent : selected ? colors.surface2 : undefined,
      }]}>
      <Text accessible={false} style={{ color: primary ? colors.accentForeground : colors.foreground, fontWeight: primary || selected ? "600" : "500" }}>{label}</Text>
    </Pressable>
  );
  const field = (label: string, value: string, change: (value: string) => void, maxLength: number, multiline = false, placeholder?: string) => (
    <View style={styles.field}>
      <Text accessible={false} style={{ color: colors.foregroundMuted, fontSize: 13 }}>{label}</Text>
      <TextInput accessibilityLabel={label} value={value} editable={!pending && !drafting} onChangeText={change}
        placeholder={placeholder} placeholderTextColor={colors.foregroundMuted}
        maxLength={maxLength} multiline={multiline} autoCapitalize="none"
        style={[styles.input, multiline && styles.multiline, { color: colors.foreground, borderColor: colors.border, backgroundColor: colors.surface1 }]} />
    </View>
  );
  const reset = () => {
    select(access.canCreate ? "create-issue" : "link");
    setRefs([]);
    setAdvanced(false);
    setPending(null);
    setResult(null);
    setError("");
    setTitle("");
    setRef("");
    setText("");
    setPr("");
    setCategory("progress");
  };
  const fits = (value: string, max: number) => {
    try {
      return !value.includes("\0") && encodeURIComponent(value.trim()).replace(/%[0-9A-F]{2}/g, "_").length <= max;
    } catch { return false; }
  };
  const overLimit = (isCreate && !fits(title, 240)) || !fits(text, 4000);
  const canSubmit = Boolean((!isCreate || access.canCreate) && !overLimit && (isCreate ? title.trim() : /^[A-Z][A-Z0-9]{0,4}-(?:PLAN-)?[1-9][0-9]{0,15}$/.test(ref.trim().toUpperCase())) &&
    (action !== "sync" || !ref.toUpperCase().includes("-PLAN-")) &&
    text.trim() &&
    (action !== "sync" || category !== "pr" || /^https:\/\/github\.com\/[\w.-]+\/[\w.-]+\/pull\/[1-9][0-9]{0,15}$/.test(pr.trim())));
  async function suggest() {
    if (running.current || pending) return;
    running.current = true;
    setDrafting(true);
    setError("");
    try {
      const suggested = await draft();
      if (!title.trim()) setTitle(suggested.title);
      if (!text.trim()) setText(suggested.text);
      setRefs(suggested.refs);
      if (suggested.refs.length === 1) {
        setRef(suggested.refs[0]);
        select("link");
      }
    } catch {
      setError("Could not draft from this conversation. You can still enter the task here.");
    } finally {
      running.current = false;
      setDrafting(false);
    }
  }
  const expired = pending && error === "Invalid or expired intake request.";
  const muted = { color: colors.foregroundMuted, fontSize: 13 };
  const choose = (next: Input["action"]) => { select(next); setAdvanced(false); setRefs([]); };
  const queue = <>
    {button("Queue for implementation", () => {}, true)}
    <Text style={muted}>Queueing needs separate owner approval. This host cannot verify exclusive execution yet.</Text>
  </>;
  return (
    <ScrollView contentContainerStyle={styles.body}>
      <Text accessibilityRole="header" style={{ color: colors.foreground, fontSize: 18, fontWeight: "600" }}>
        {result ? result.identifier : action === "create-issue" ? "New task" : labels[action]}
      </Text>
      <Text style={muted}>{access.project} · {access.repository ?? "Target unconfirmed"} · {access.branch ?? "Branch unconfirmed"}</Text>
      {result ? (
        <>
          <Text accessibilityLiveRegion="polite" style={{ color: colors.foreground }}>
            {action === "create-issue" ? "Saved to backlog. No agents started." : "Saved and linked to this thread."}
          </Text>
          {button(`Open ${result.identifier}`, () => {
            void openExternalUrl(result.url).catch(() => setError("Could not open this task."));
          })}
          {action !== "create-plan" && !result.identifier.includes("-PLAN-") ? queue : null}
          {button("+ New task", reset)}
        </>
      ) : (
        <>
          {!pending && action !== "sync" ? button(drafting ? "Reading thread…" : "Draft from conversation", () => { void suggest(); }, drafting) : null}
          {refs.length ? <View style={styles.choices}>
            <Text style={muted}>Existing work in this thread</Text>
            {refs.map((id) => button(id, () => { setRef(id); choose("link"); }, !!pending, id === ref))}
            {access.canCreate ? button("Create separate task", () => choose("create-issue"), !!pending) : null}
          </View> : null}
          {isCreate
            ? field("Title", title, setTitle, 240, false, "Short summary of the task")
            : field(action === "link" ? "Issue or plan" : "Issue", ref, setRef, 64, false, action === "link" ? "e.g. PROJ-12 or PROJ-PLAN-3" : "e.g. PROJ-12")}
          {action === "sync" ? (
            <View style={styles.choices}>
              {(["progress", "decision", "pr"] as const).map((type) =>
                button(type === "pr" ? "PR evidence" : type === "decision" ? "Decision" : "Progress",
                  () => setCategory(type), Boolean(pending), category === type))}
            </View>
          ) : null}
          {action === "sync" && category === "pr" ? field("GitHub pull request URL", pr, setPr, 512, false, "https://github.com/org/repo/pull/123") : null}
          {field(action === "sync" ? "Summary" : "Scope and acceptance criteria", text, setText, 4000, true, action === "sync" ? "What changed or was decided" : "Expected behavior and verification criteria")}
          {expired ? <>
            <Text style={muted}>Check Lific and this thread for the original update before clearing this request.</Text>
            {button("I checked Lific and the thread. Clear request", () => {
              retry?.forget(pending);
              reset();
            }, false, false, true)}
          </> : <View style={styles.choices}>
            {button(busy ? "Saving…" : pending ? "Retry same request" : labels[action], () => { void submit(); },
              busy || drafting || !canSubmit || (refs.length > 1 && action !== "link"), true, true)}
            {!pending ? button(advanced ? "Less" : "More options", () => setAdvanced(!advanced), drafting) : null}
          </View>}
          {overLimit ? <Text accessibilityRole="alert" style={{ color: colors.statusWarning }}>Use up to 240 bytes for the title and 4,000 bytes for scope.</Text> : null}
          {!overLimit && !canSubmit && (title.trim() || ref.trim() || text.trim() || pr.trim()) ? (
            <Text style={muted}>
              {isCreate && !title.trim() ? "Enter a title to continue."
                : !isCreate && !/^[A-Z][A-Z0-9]{0,4}-(?:PLAN-)?[1-9][0-9]{0,15}$/.test(ref.trim().toUpperCase()) ? "Enter a valid reference like PROJ-12."
                : action === "sync" && ref.toUpperCase().includes("-PLAN-") ? "Progress updates must target an issue, not a plan."
                : action === "sync" && category === "pr" && !/^https:\/\/github\.com\/[\w.-]+\/[\w.-]+\/pull\/[1-9][0-9]{0,15}$/.test(pr.trim()) ? "Enter a full GitHub pull request URL."
                : !text.trim() ? `Add ${action === "sync" ? "a summary" : "scope and acceptance criteria"} to continue.`
                : ""}
            </Text>
          ) : null}
          {action === "create-issue" ? <Text style={muted}>Saving adds a backlog task and a thread link. No agents start.</Text> : null}
          {advanced && !pending ? <View style={styles.choices}>
            {(Object.keys(labels) as Input["action"][]).filter((key) => key !== action && (access.canCreate || !key.startsWith("create-")))
              .map((key) => button(key === "create-issue" ? "+ New task" : labels[key], () => choose(key), drafting))}
          </View> : null}
        </>
      )}
      {error ? <Text accessibilityLiveRegion="polite" style={{ color: colors.statusWarning }}>{error}</Text> : null}
    </ScrollView>
  );
}

export function contributeLificIntake(client: PluginClientContext, useActivity: () => ActivitySnapshot | null) {
  // A transient activity outage unmounts both entry points. Keep ambiguous
  // writes in this client only, and restore them after a fresh access check.
  const retries = new Map<string, Input>();
  type PostingRoute = Route & { viewer: string };
  function form(route: PostingRoute, access: Access, theme: PluginComposerPillPopoverProps["theme"]) {
    const { viewer, channel, root } = route;
    const scope = JSON.stringify([viewer, channel, root, access.project, access.repository, access.branch]);
    return <IntakeForm key={scope} route={{ channel, root }} access={access} theme={theme}
      retry={{
        input: retries.get(scope),
        remember(input) { retries.set(scope, input); },
        forget(input) { if (retries.get(scope)?.request === input.request) retries.delete(scope); },
      }}
      draft={() => client.rpc(lificDraft, { channel, root })} apply={(input) => client.rpc(lificIntake, input)} />;
  }
  function usePostingRoute(agentId: string) {
    const route = useRoute(agentId);
    const activity = useActivity();
    return route && activity?.viewer && activity.status === "live" && !freshness(activity, Date.now() / 1000).stale &&
      activity.channels.some((channel) => channel.channel === route.channel && channel.canPost === true) ? { ...route, viewer: activity.viewer } : null;
  }
  function usePermission(route: PostingRoute | null) {
    const viewer = route?.viewer;
    const channel = route?.channel;
    const root = route?.root;
    const [attempt, retryAccess] = useState(0);
    const [permission, setPermission] = useState<PostingRoute & { access: Access | null } | null>(null);
    useEffect(() => {
      setPermission(null);
      if (!viewer || !channel || !root) return;
      let current = true;
      let retry: ReturnType<typeof setTimeout> | undefined;
      const probe = (attempt: number) => {
        void client.rpc(lificAccess, { channel, root }).then(
          (access) => { if (current) setPermission({ viewer, channel, root, access }); },
          () => {
            if (!current) return;
            setPermission({ viewer, channel, root, access: null });
            if (attempt < 2) retry = setTimeout(() => probe(attempt + 1), 1000 * (attempt + 1));
          },
        );
      };
      void client.rpc(lificFixture, { channel, root }).then(
        (capability) => { if (current && capability?.available === true) probe(0); },
        () => { /* Opted out or older host. No controls or access retries. */ },
      );
      return () => { current = false; clearTimeout(retry); };
    }, [viewer, channel, root, attempt]);
    return permission?.viewer === viewer && permission?.channel === channel && permission?.root === root && permission
      ? { ...permission, retry: () => retryAccess((count) => count + 1) } : null;
  }
  function Popover({ agentId, theme }: PluginComposerPillPopoverProps) {
    const route = usePostingRoute(agentId);
    const permission = usePermission(route);
    if (route && permission?.access === null) {
      return <Pressable accessibilityRole="button" accessibilityLabel="Retry project access" onPress={permission.retry}
        style={({ pressed }) => [styles.button, { borderColor: theme.colors.border, opacity: pressed ? 0.72 : 1 }]}>
        <Text accessible={false} style={{ color: theme.colors.foreground }}>Retry project access</Text>
      </Pressable>;
    }
    if (!route || (permission && !permission.access?.enabled)) {
      return <Text accessibilityLiveRegion="polite" style={{ color: theme.colors.foreground }}>New tasks are unavailable in this thread.</Text>;
    }
    if (!permission?.access) return <Text accessibilityLiveRegion="polite" style={{ color: theme.colors.foreground }}>Checking project access…</Text>;
    return form(route, permission.access, theme);
  }
  function Pill({ agentId, openPopover }: PluginComposerPillItemProps) {
    const route = usePostingRoute(agentId);
    const permission = usePermission(route);
    if (route && permission?.access === null) {
      return <ComposerPill icon="Plus" label="Retry project access" title="Retry project access" onPress={permission.retry} />;
    }
    return route && permission?.access?.enabled
      ? <ComposerPill icon="Plus" label="+ New task" title="+ New task" onPress={() => openPopover(Popover)} /> : null;
  }
  if (typeof client.addComposerPillItem === "function") {
    return client.addComposerPillItem({ id: "buzz-lific-intake", title: "+ New task", Component: Pill });
  }
  type FooterProps = Pick<PluginComposerPillPopoverProps, "agentId" | "theme">;
  function Footer({ agentId, theme }: FooterProps) {
    const route = usePostingRoute(agentId);
    const permission = usePermission(route);
    const [open, setOpen] = useState("");
    if (route && permission?.access === null) {
      return <Pressable accessibilityRole="button" accessibilityLabel="Retry project access" onPress={permission.retry}
        style={({ pressed }) => [styles.button, { borderColor: theme.colors.border, opacity: pressed ? 0.72 : 1 }]}>
        <Text accessible={false} style={{ color: theme.colors.foreground }}>Retry project access</Text>
      </Pressable>;
    }
    if (!route || !permission?.access?.enabled) return null;
    const scope = JSON.stringify([route.viewer, route.channel, route.root]);
    return open === scope
      ? form(route, permission.access, theme)
      : <Pressable accessibilityRole="button" accessibilityLabel="+ New task" onPress={() => setOpen(scope)}
          style={({ pressed }) => [styles.button, { borderColor: theme.colors.border, opacity: pressed ? 0.72 : 1 }]}>
        <Text accessible={false} style={{ color: theme.colors.foreground }}>+ New task</Text>
      </Pressable>;
  }
  return typeof client.addChatFooterItem === "function"
    ? client.addChatFooterItem({ id: "buzz-lific-intake", Component: Footer }) : () => {};

}

const styles = StyleSheet.create({
  body: { padding: 12, gap: 12 },
  choices: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  field: { gap: 4 },
  input: { borderWidth: 1, borderRadius: 8, paddingHorizontal: 10, paddingVertical: 8, minHeight: 44 },
  multiline: { minHeight: 96, textAlignVertical: "top" },
  button: { borderWidth: 1, borderRadius: 8, minHeight: 44, minWidth: 44, justifyContent: "center", alignItems: "center", paddingHorizontal: 12, paddingVertical: 8 },
});
