import { useEffect, useState } from "react";
import { View } from "react-native";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsInput, SettingsRow, SettingsSelect } from "@getpaseo/plugin/client/ui";
import {
  defaultModelPolicy, hostedProviderModels, hostedProviders, hostedSetModelPolicy, modelEfforts, modelPolicy,
  type HostedAccounts, type HostedProvider, type LevelSpec, type ModelPolicy, type ProviderModel, type ProviderModels, type ProviderTarget,
} from "../shared/hosted-accounts";
import { Announce, message, type Notice } from "./hosted-accounts";

type Perform = (action: () => Promise<void>, failed: (error: unknown) => void) => Promise<void>;

const LEVELS = [["standard", "Standard"], ["deep", "Deep"]] as const;
type PolicyLevel = (typeof LEVELS)[number][0];

function cloneTarget(target?: ProviderTarget): ProviderTarget | undefined {
  if (!target) return undefined;
  const copy: ProviderTarget = {};
  if (target.model !== undefined) copy.model = target.model;
  if (target.effort !== undefined) copy.effort = target.effort;
  return copy;
}

function cloneLevelSpec(spec?: LevelSpec): LevelSpec {
  const copy: LevelSpec = {};
  if (spec?.claude !== undefined) copy.claude = cloneTarget(spec.claude);
  if (spec?.codex !== undefined) copy.codex = cloneTarget(spec.codex);
  if (spec?.gemini !== undefined) copy.gemini = cloneTarget(spec.gemini);
  if (spec?.grok !== undefined) copy.grok = cloneTarget(spec.grok);
  return copy;
}

type Option = { value: string; label: string };

/**
 * Model choices from the provider's listing: "Provider default", each listed
 * model with its description, and a saved model the provider no longer
 * offers, so it stays visible and can be changed.
 */
export function modelOptions(models: readonly ProviderModel[], saved: string | undefined, providerName: string): Option[] {
  const options: Option[] = [{ value: "", label: "Provider default" }];
  if (saved && !models.some(m => m.id === saved)) options.push({ value: saved, label: `${saved} (not offered by this ${providerName})` });
  for (const m of models) options.push({ value: m.id, label: m.description ? `${m.id} · ${m.description}` : m.id });
  return options;
}

/**
 * Effort choices: the selected model's reported efforts when known, else the
 * fixed set. A saved effort outside that set stays visible and selectable.
 */
export function effortOptions(model: ProviderModel | undefined, saved: string | undefined): Option[] {
  const efforts: readonly string[] = model?.efforts?.length ? model.efforts : modelEfforts;
  const options: Option[] = [{ value: "", label: "Provider default" }];
  if (saved && !efforts.includes(saved)) options.push({ value: saved, label: `${saved} (not offered by this model)` });
  for (const e of efforts) options.push({ value: e, label: e === model?.default_effort ? `${e} (model default)` : e });
  return options;
}

/**
 * Deep-clone the stored policy verbatim so custom CLI levels, custom
 * `default_level`, and omitted fields ("Provider default") are never
 * overwritten or dropped. Only seeds `defaultModelPolicy` when no policy is
 * stored yet.
 */
function clonePolicy(policy?: ModelPolicy): ModelPolicy {
  const source = policy ?? defaultModelPolicy;
  const levels: Record<string, LevelSpec> = {};
  for (const [name, spec] of Object.entries(source.levels)) {
    levels[name] = cloneLevelSpec(spec);
  }
  return {
    version: 1,
    default_level: source.default_level,
    levels,
  };
}

/**
 * Defaults editor under Routing & personas: provider × standard/deep model
 * and reasoning effort via gateway-allowed `set_model_policy`.
 */
export function ModelSummary({ accounts }: { accounts: HostedAccounts }) {
  const policy = accounts.model_policy ?? defaultModelPolicy;
  return <View>
    <SettingsRow label={accounts.model_policy ? `Default level · ${policy.default_level}` : "Built-in levels"}
      hint={accounts.model_policy ? undefined : "Without a saved policy or level, agents keep their own model and effort on the same runtime. Other runtimes use provider defaults."} />
    {LEVELS.map(([level, label]) => <SettingsRow key={level} label={label}
      hint={hostedProviders.map(([id, name]) => {
        const target = (policy.levels[level] ?? policy.levels[policy.default_level])?.[id];
        return `${name} · ${target?.model ?? "provider model"} / ${target?.effort ?? "default effort"}`;
      }).join("\n")} />)}
  </View>;
}

export function ModelPolicyEditor({ open, accounts, targetRevision, locked, perform, active, onUpdated }: {
  open: boolean; accounts: HostedAccounts; targetRevision: string; locked: boolean;
  perform: Perform; active: { current: boolean }; onUpdated: (store: HostedAccounts) => void;
}) {
  const [focus, setFocus] = useState<PolicyLevel>("standard");
  const savePolicy = useRpc(hostedSetModelPolicy);
  const listModels = useRpc(hostedProviderModels);
  // Null until the listing arrives or when it fails: every model is then free text.
  const [catalog, setCatalog] = useState<ProviderModels | null>(null);
  const [draft, setDraft] = useState<ModelPolicy>(() => clonePolicy(accounts.model_policy));
  const [generation, setGeneration] = useState(0);
  const [notice, setNotice] = useState<Notice>(null);

  useEffect(() => {
    if (!open) return;
    let current = true;
    listModels({ targetRevision }).then(models => { if (current) setCatalog(models); }, () => {});
    return () => { current = false; };
  }, [targetRevision, open]);

  useEffect(() => {
    setDraft(clonePolicy(accounts.model_policy));
    setGeneration(v => v + 1);
  }, [JSON.stringify(accounts.model_policy)]);

  if (!open) return null;

  const updateTarget = (level: PolicyLevel, provider: HostedProvider, patch: { model?: string; effort?: string }) => {
    setDraft(current => {
      const spec: LevelSpec = { ...(current.levels[level] ?? {}) };
      const prev: ProviderTarget = { ...(spec[provider] ?? {}) };
      const nextTarget: ProviderTarget = { ...prev, ...patch };
      if (!nextTarget.model) delete nextTarget.model;
      if (!nextTarget.effort) delete nextTarget.effort;
      if (nextTarget.model === undefined && nextTarget.effort === undefined) {
        delete spec[provider];
      } else {
        spec[provider] = nextTarget;
      }
      return {
        ...current,
        levels: {
          ...current.levels,
          [level]: spec,
        },
      };
    });
  };

  const parsed = modelPolicy.safeParse(draft);
  const currentSerialized = JSON.stringify(clonePolicy(accounts.model_policy));
  const changed = !accounts.model_policy || JSON.stringify(draft) !== currentSerialized;
  const customLevels = Object.keys(draft.levels).filter(name => name !== "standard" && name !== "deep");

  return <View>
    <SettingsRow label="Model & effort defaults"
      hint={[
        "Choose the model and reasoning effort each provider uses for Standard and Deep personas.",
        customLevels.length ? `Preserving additional custom levels: ${customLevels.join(", ")}.` : undefined,
      ].filter(Boolean).join(" ")} />
    <SettingsSelect<PolicyLevel> label="Edit level" value={focus} disabled={locked}
      options={LEVELS.map(([value, label]) => ({ value, label }))} onValueChange={setFocus} />
    {LEVELS.filter(([level]) => level === focus).map(([level, levelLabel]) => <View key={level}>
      <SettingsRow label={`${levelLabel} level`} />
      {hostedProviders.map(([provider, providerName]) => {
        const target = draft.levels[level]?.[provider];
        const listed = catalog?.[provider]?.length ? catalog[provider] : null;
        return <View key={`${level}-${provider}`}>
          {listed
            ? <SettingsSelect<string>
              label={`${levelLabel} · ${providerName} model`}
              value={target?.model ?? ""}
              disabled={locked}
              options={modelOptions(listed, target?.model, providerName)}
              onValueChange={value => updateTarget(level, provider, { model: value || undefined })}
            />
            : <SettingsInput
              key={`model-${level}-${provider}-${generation}`}
              label={`${levelLabel} · ${providerName} model`}
              hint={catalog ? `This host cannot list ${providerName} models. Enter a model ID.` : undefined}
              initialValue={target?.model ?? ""}
              disabled={locked}
              onChangeText={(value: string) => updateTarget(level, provider, { model: value.trim() || undefined })}
            />}
          <SettingsSelect<string>
            label={`${levelLabel} · ${providerName} effort`}
            value={target?.effort ?? ""}
            disabled={locked}
            options={effortOptions(listed?.find(m => m.id === target?.model), target?.effort)}
            onValueChange={value => updateTarget(level, provider, { effort: value || undefined })}
          />
        </View>;
      })}
    </View>)}
    {!parsed.success && <SettingsRow label="Check model defaults." error={parsed.error.issues[0]?.message} />}
    <SettingsAction label="Save model and effort defaults for all providers." actionLabel="Save model defaults"
      disabled={locked || !parsed.success || !changed}
      onPress={() => !locked && parsed.success && void perform(async () => {
        const result = await savePolicy({ targetRevision, revision: accounts.revision, policy: parsed.data });
        if (!active.current) return;
        onUpdated(result);
        setNotice({ message: "Model defaults saved.", error: false });
      }, error => setNotice({ message: message(error, "Could not save model defaults."), error: true }))} />
    {accounts.model_policy && <SettingsAction label="Clear the policy. Explicit levels use built-in defaults. Other agents return to agent or provider defaults." actionLabel="Reset model defaults"
      disabled={locked}
      onPress={() => !locked && void perform(async () => {
        const result = await savePolicy({ targetRevision, revision: accounts.revision, policy: null });
        if (!active.current) return;
        onUpdated(result);
        setNotice({ message: "Model defaults reset to built-in values.", error: false });
      }, error => setNotice({ message: message(error, "Could not reset model defaults."), error: true }))} />}
    <Announce notice={notice} label="Model defaults" />
  </View>;
}
