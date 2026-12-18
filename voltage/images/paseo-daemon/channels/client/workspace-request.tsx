import { useRpc } from "@getpaseo/plugin/client";
import { Action, Modal, SettingsAction, SettingsCard, SettingsInput, SettingsRow, SettingsSelect, SettingsSwitch } from "@getpaseo/plugin/client/ui";
import { useRef, useState } from "react";
import { View } from "react-native";
import { createWorkspace, workspaceAddTeammates, maxWorkspaceAgents, maxWorkspaceTeammates, requestWorkspace, workspaceAccess, workspaceTeam } from "../shared/contracts";
import { createSummary, reviewSummary, type Named } from "./workspace-team";

/**
 * A request ID: random, not secret. It only makes retries of one create
 * idempotent; some clients have no `crypto.randomUUID`.
 */
export function requestId() {
  return globalThis.crypto?.randomUUID?.() ??
    "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (c) => {
      const r = Math.floor(Math.random() * 16);
      return (c === "x" ? r : (r & 3) | 8).toString(16);
    });
}

/** How this daemon can add a workspace: create it under the owner's grant, or ask for approval. */
type Mode = "failed" | "checking" | "create" | "request";
/** The direct create's steps: choose, review exactly who joins, then the result. */
type Step = "edit" | "review" | "done";
type Team = { agents: Named[]; agentsError: string | null; people: Named[] | null; peopleError: string | null };
type Attempt = { name: string; request: string; createdAt: number; agents: string[]; teammates: string[] };
/** How many times this attempt was sent: only a refusal of the first send proves nothing was created. */
type Sent = { sends: number };
type Created = { directory: string; joined: string[] | null; teammates: { pubkey: string; ok: boolean; message: string | null }[] };

const short = (pubkey: string) => `${pubkey.slice(0, 8)}…`;
const validName = (name: string) => /[a-z0-9]/i.test(name);

export function WorkspaceRequestForm({ title = "Ghost Kitchen workspace" }: { title?: string }) {
  const [advanced, setAdvanced] = useState(false);
  const send = useRpc(requestWorkspace);
  const create = useRpc(createWorkspace);
  const access = useRpc(workspaceAccess);
  const readTeam = useRpc(workspaceTeam);
  const addTeammates = useRpc(workspaceAddTeammates);
  const sends = useRef<Sent>({ sends: 0 });
  const sending = useRef(false);
  // Only the newest open's reads may write their result.
  const generation = useRef(0);
  // One create attempt keeps its ID, signing time and choices across retries
  // and across closing the form, so a lost reply never creates a second
  // channel and a retry never changes who joins.
  const attempt = useRef<Attempt | null>(null);
  const [open, setOpen] = useState(false);
  const [mode, setMode] = useState<Mode>("checking");
  const [members, setMembers] = useState(false);
  const [team, setTeam] = useState<Team | null>(null);
  const [step, setStep] = useState<Step>("edit");
  const [name, setName] = useState("");
  const [agents, setAgents] = useState<string[]>([]);
  const [teammates, setTeammates] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [sent, setSent] = useState("");
  const [created, setCreated] = useState<Created | null>(null);
  const [error, setError] = useState("");

  function show() {
    const current = ++generation.current;
    setOpen(true);
    setAdvanced(false);
    setMode("checking");
    // A failed read never authorizes an empty selection.
    setTeam(null);
    const loadTeam = (members: boolean) => readTeam({}).then(
      (loaded) => {
        if (current !== generation.current) return;
        setTeam(loaded);
        if (!attempt.current) setAgents(loaded.agents.map(agent => agent.pubkey));
      },
      () => {
        if (current === generation.current) setTeam({
          agents: [], agentsError: "Your agents could not be loaded. Close the form and open it again to retry.",
          people: members ? [] : null, peopleError: null,
        });
      },
    );
    access({}).then(({ create, members }) => {
      if (current !== generation.current) return;
      setMembers(members);
      setMode(attempt.current || create ? "create" : "request");
      void loadTeam(members);
    }, () => {
      if (current !== generation.current) return;
      setMode("failed");
    });
  }

  function reset() {
    attempt.current = null;
    setStep("edit");
    setName("");
    setAgents([]);
    setTeammates([]);
    setSent("");
    setCreated(null);
    setError("");
  }

  function close() {
    generation.current++;
    setOpen(false);
    setTeam(null);
    if (sending.current) return;
    // An unconfirmed create stays as sent, so reopening retries the same one.
    if (attempt.current && !created) return;
    reset();
  }

  // A direct create's choices freeze once sent.
  const changeName = (next: string) => setName(next);

  const toggle = (list: string[], key: string, on: boolean) => (on ? [...list.filter((k) => k !== key), key] : list.filter((k) => k !== key));

  async function submit() {
    if (sending.current || !validName(name) || (!attempt.current && (!team || team.agentsError || agents.length > maxWorkspaceAgents))) return;
    sending.current = true;
    setBusy(true);
    setError("");
    try {
      const workspaceName = name.trim();
      if (mode === "create") {
        if (!attempt.current) {
          attempt.current = {
            name: workspaceName, request: requestId(), createdAt: Math.floor(Date.now() / 1000),
            agents: [...agents], teammates: [...teammates],
          };
          sends.current = { sends: 0 };
        }
        const first = ++sends.current.sends === 1;
        const result = await create(attempt.current);
        if (!result.accepted) {
          // The relay refused the very first send, which rolled everything
          // back: nothing exists, so the choices may change. A later send may
          // follow one that committed, so its refusal keeps the request.
          if (!first) throw new Error(`${result.refused} The workspace may already exist: Retry checks the same request.`);
          attempt.current = null;
          setError(result.refused);
          setStep("edit");
          return;
        }
        setCreated(result);
        setStep("done");
      } else {
        // The owner reviews exactly this choice; an empty list proposes no agents.
        await send({ name: workspaceName, agents: [...agents] });
        setSent(workspaceName);
      }
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "Could not confirm the request. Check the connection and retry.");
    } finally {
      sending.current = false;
      setBusy(false);
    }
  }

  /**
   * The result screen's Retry: add only the teammates that were not added.
   * The create is resent only to confirm agents whose membership is unknown.
   */
  async function retryRemaining() {
    if (sending.current || !attempt.current || !created) return;
    if (created.joined === null && attempt.current.agents.length) return submit();
    const failed = created.teammates.filter(({ ok }) => !ok).map(({ pubkey }) => pubkey);
    if (!failed.length) return;
    sending.current = true;
    setBusy(true);
    setError("");
    try {
      const { teammates: retried } = await addTeammates({ channel: attempt.current.request, teammates: failed });
      setCreated((current) => current && {
        ...current,
        teammates: current.teammates.map((entry) => retried.find(({ pubkey }) => pubkey === entry.pubkey) ?? entry),
      });
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "Could not confirm the teammates. Check the connection and retry.");
    } finally {
      sending.current = false;
      setBusy(false);
    }
  }

  const direct = mode === "create";
  const choosing = (direct || mode === "request") && !sent;
  const locked = busy || !!attempt.current;
  const people = team?.people ?? [];
  const nameOf = (pubkey: string) =>
    team?.agents.find((agent) => agent.pubkey === pubkey)?.name ?? people.find((person) => person.pubkey === pubkey)?.name ?? short(pubkey);
  const chosenAgents = attempt.current?.agents ?? agents;
  const chosenTeammates = attempt.current?.teammates ?? teammates;
  const review = team ? reviewSummary({ agents: team.agents, chosenAgents, chosenTeammates, nameOf }) : null;
  const result = created ? createSummary({ created, agents: chosenAgents, nameOf }) : null;

  return (
    <>
      <Action title={title} icon="FolderPlus" onPress={show} />
      {open && (
        <Modal title={direct ? "Create a Ghost Kitchen workspace" : "Request a Ghost Kitchen workspace"} open={open} onOpenChange={(next) => { if (!next) close(); }}>
          <Modal.Content>
            {mode === "failed" && <SettingsCard>
              <SettingsAction label="Could not check workspace permissions." actionLabel="Retry" onPress={show} />
            </SettingsCard>}
            {mode === "checking" && <SettingsCard><SettingsRow label="Checking what your owner's grant allows…" /></SettingsCard>}

            {choosing && step === "edit" && (
              <>
                <SettingsCard>
                  <SettingsInput label="Workspace name" initialValue={name} onChangeText={changeName} disabled={locked} />
                  <SettingsRow
                    label="Private"
                    hint="Only members can find the channel and read it. Ghost Kitchen community members can read the workspace display name, channel ID, and source repository names."
                  />
                </SettingsCard>
                <SettingsCard>
                  {team && !team.agentsError && <>
                    <SettingsAction label={`Agents joining (${agents.length})`} actionLabel={advanced ? "Hide advanced" : "Advanced"}
                      hint="Your team joins privately. Exclude agents under Advanced." onPress={() => setAdvanced(!advanced)} />
                    {agents.length > maxWorkspaceAgents && <SettingsRow label="Up to 64 agents can join at once."
                      hint="Exclude agents under Advanced, then add the rest in Agents in channels." />}
                    {advanced && <SettingsAction label="Agents joining" actionLabel="Exclude all" disabled={locked} onPress={() => setAgents([])} />}
                  </>}
                  {!team && <SettingsRow label="Loading your agents…" />}
                  {team?.agentsError && <>
                    <SettingsRow label="Agents not loaded" error={team.agentsError} />
                    <SettingsAction label="Reload team" actionLabel="Retry" onPress={show} />
                  </>}
                  {team && !team.agentsError && team.agents.length === 0 && (
                    <SettingsRow label="You have no agents to add." hint="The workspace starts with you and this hosted daemon." />
                  )}
                  {advanced && team?.agents.map((agent) => (
                    <SettingsSwitch
                      key={agent.pubkey}
                      label={agent.name}
                      hint={short(agent.pubkey)}
                      value={agents.includes(agent.pubkey)}
                      disabled={locked || (!agents.includes(agent.pubkey) && agents.length >= maxWorkspaceAgents)}
                      onValueChange={(on: boolean) => setAgents((list) => toggle(list, agent.pubkey, on))}
                    />
                  ))}
                </SettingsCard>
                <SettingsCard>
                  {!direct ? (
                    <SettingsRow
                      label="Teammate"
                      hint="Your owner chooses a teammate when approving this request on the personal Paseo host."
                    />
                  ) : !members ? (
                    <SettingsRow
                      label="Teammates"
                      hint="Your owner's grant does not include Manage channel members, so this daemon cannot add people. After you create the workspace, add teammates on your personal host in Ghost Kitchen Setup → People in channels."
                    />
                  ) : (
                    <>
                      <SettingsRow label="Teammates (optional)" hint="People you add can read and post in the channel. They cannot use your agents." />
                      {team?.peopleError && <SettingsRow label="People not loaded" error={team.peopleError} />}
                      {teammates.map((pubkey) => (
                        <SettingsSwitch
                          key={pubkey}
                          label={nameOf(pubkey)}
                          hint={`${short(pubkey)} · joins as a member`}
                          value
                          disabled={locked}
                          onValueChange={(on: boolean) => { if (!on) setTeammates((list) => toggle(list, pubkey, false)); }}
                        />
                      ))}
                      {team && !team.peopleError && (
                        <SettingsSelect
                          label="Add a teammate"
                          hint="Names are not unique: check the short key."
                          value=""
                          disabled={locked || teammates.length >= maxWorkspaceTeammates}
                          onValueChange={(pubkey: string) => { if (pubkey) setTeammates((list) => toggle(list, pubkey, true)); }}
                          options={[
                            { label: people.length ? "Choose a person" : "No other people in this community", value: "" },
                            ...people.filter(({ pubkey }) => !teammates.includes(pubkey))
                              .map(({ pubkey, name: person }) => ({ label: `${person} · ${short(pubkey)}`, value: pubkey })),
                          ]}
                        />
                      )}
                    </>
                  )}
                </SettingsCard>
                <SettingsCard>
                  <View accessibilityLiveRegion="polite" role="status">
                    {error && <SettingsRow label="Nothing was created" error={error} />}
                  </View>
                  <SettingsAction
                    label={direct ? "Check exactly who joins before anything is created." : "Check exactly what your owner will review."}
                    actionLabel="Review"
                    disabled={!team || !!team.agentsError || agents.length > maxWorkspaceAgents || !validName(name)}
                    onPress={() => { setError(""); setStep("review"); }}
                  />
                </SettingsCard>
              </>
            )}

            {choosing && step === "review" && review && (
              <SettingsCard>
                <SettingsRow label={`Review ${name.trim()}`} hint={direct
                  ? "Private channel. Your owner key owns it."
                  : "Private channel, created when your owner approves it on the personal Paseo host. Your owner can turn off any of these agents but cannot add others."} />
                <SettingsRow label={direct ? `Who joins (${review.joining.length})` : `Who joins after approval (${review.joining.length})`}
                  hint={(direct ? review.joining : [...review.joining, "A teammate, if your owner chooses one"]).join("\n")} />
                {review.left.length > 0 && <SettingsRow label="Not joining" hint={review.left.join(", ")} />}
                <SettingsRow
                  label="What stays off"
                  hint="Your agents are not shared, so teammates cannot invoke them, and their activity is not published to the channel. To share an agent, use Share in Ghost Kitchen Setup on your personal Paseo host. This daemon's grant does not change."
                />
                {!attempt.current && (
                  <SettingsAction label={direct ? "Change the name, agents or teammates." : "Change the name or agents."} actionLabel="Back" disabled={busy} onPress={() => setStep("edit")} />
                )}
                {direct ? (
                  <SettingsAction
                    label={attempt.current
                      ? "Retry sends the same request: anything already created or added stays as it is, and nothing is created twice."
                      : "Create the private channel and its workspace with exactly these members."}
                    actionLabel={busy ? "Creating…" : attempt.current ? "Retry" : "Create workspace"}
                    disabled={busy}
                    onPress={submit}
                  />
                ) : (
                  <SettingsAction
                    label="Send this request to your owner for approval on the personal Paseo host."
                    actionLabel={busy ? "Sending…" : error ? "Retry" : "Request approval"}
                    disabled={busy}
                    onPress={submit}
                  />
                )}
                <View accessibilityLiveRegion="polite" role="status">
                  {error && <SettingsRow label={direct ? "Workspace not confirmed" : "Request not confirmed"} error={error} />}
                </View>
              </SettingsCard>
            )}

            {direct && step === "done" && result && (
              <SettingsCard>
                <View accessibilityLiveRegion="polite" role="status">
                  <SettingsRow
                    label={result.complete ? "Workspace created." : "Workspace created; some steps need attention."}
                    hint={`${name.trim()} (${created?.directory}) is ready. It appears in your project list within about a minute.`}
                  />
                </View>
                <SettingsRow label={`Joined (${result.joined.length})`} hint={result.joined.join("\n")} />
                {result.problems.map((problem) => <SettingsRow key={problem.key} label={problem.label} error={problem.message} />)}
                {result.retry && (
                  <SettingsAction
                    label="Retry adds only the teammates who were not added. The workspace is not created again, and people already added stay added."
                    actionLabel={busy ? "Retrying…" : "Retry"}
                    disabled={busy}
                    onPress={retryRemaining}
                  />
                )}
                <View accessibilityLiveRegion="polite" role="status">
                  {error && <SettingsRow label="Retry not confirmed" error={error} />}
                </View>
              </SettingsCard>
            )}

            {mode === "request" && (
              <SettingsCard>
                <View accessibilityLiveRegion="polite" role="status">
                  {sent && (
                    <SettingsRow
                      label="Request sent."
                      hint={`On your personal Paseo host, open Workspace requests in the sidebar, review ${sent}, then choose Approve workspace. Only the agents you chose and approve join. It will appear here after approval.`}
                    />
                  )}
                </View>
                {sent && <SettingsRow
                  label="Browsing the hosted host?"
                  hint="In Paseo Settings, select your personal host, open Plugins → Installed → Ghost Kitchen Setup, and choose Open inbox. You can do this without a local workspace."
                />}
                <SettingsRow
                  label="Create workspaces from here?"
                  hint="On your personal Paseo host, open Ghost Kitchen Setup, choose Create channels and workspaces under Hosted channel permissions, and run setup. Until then, requests need approval there."
                />
                <SettingsRow label="Missing Workspace requests?" hint="Update Ghost Kitchen Setup on your personal Paseo host." />
              </SettingsCard>
            )}
          </Modal.Content>
        </Modal>
      )}
    </>
  );
}
