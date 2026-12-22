import { useEffect, useState } from "react";
import { View } from "react-native";
import { useRpc } from "@getpaseo/plugin/client";
import { SettingsAction, SettingsRow, SettingsSelect } from "@getpaseo/plugin/client/ui";
import {
  hostedPool, providerLabel, type HostedAccount, type HostedAccounts,
} from "../shared/hosted-accounts";
import { Announce, message, type Notice } from "./hosted-accounts";

type Perform = (action: () => Promise<void>, failed: (error: unknown) => void) => Promise<void>;

/**
 * Pool order editor under Routing & personas. Uses gateway-allowed `pool`
 * (`tiers: string[][]`, up to 4 priority tiers). Launches spread across Tier 1
 * and move to Tier 2+ only when earlier tiers are exhausted.
 */
export function PoolOrder({ open, accounts, targetRevision, locked, perform, active, onUpdated }: {
  open: boolean; accounts: HostedAccounts; targetRevision: string; locked: boolean;
  perform: Perform; active: { current: boolean }; onUpdated: (store: HostedAccounts) => void;
}) {
  const savePool = useRpc(hostedPool);
  const savedTiers = accounts.pool?.tiers ?? [];
  const [tiers, setTiers] = useState<string[][]>(savedTiers);
  const [adding, setAdding] = useState("");
  const [notice, setNotice] = useState<Notice>(null);

  useEffect(() => {
    setTiers(accounts.pool?.tiers ?? []);
  }, [JSON.stringify(savedTiers)]);

  if (!open) return null;

  const byId = new Map(accounts.accounts.map(a => [a.id, a]));
  const labelOf = (id: string) => {
    const account = byId.get(id);
    return account ? `${providerLabel(account.provider)} · ${account.alias}` : `Account ${id.slice(3, 11)}`;
  };
  const ready = accounts.accounts.filter(a => a.status === "ready" && !a.cleanup_pending);
  const pooledIds = new Set(tiers.flat());
  const available = ready.filter(a => !pooledIds.has(a.id));
  const changed = JSON.stringify(tiers) !== JSON.stringify(savedTiers);

  const normalize = (next: string[][]) => next.filter(tier => tier.length > 0).slice(0, 4);

  const addAccount = (id: string) => {
    if (!id || locked || pooledIds.has(id)) return;
    setTiers(current => {
      if (current.length < 4) return [...current, [id]];
      return current.map((tier, idx) => idx === current.length - 1 ? [...tier, id] : tier);
    });
    setAdding("");
  };

  const removeAccount = (id: string) => {
    setTiers(current => normalize(current.map(tier => tier.filter(item => item !== id))));
  };

  const moveTier = (id: string, delta: -1 | 1) => {
    setTiers(current => {
      const from = current.findIndex(tier => tier.includes(id));
      if (from < 0) return current;
      const to = from + delta;
      const stripped = current.map(tier => tier.filter(item => item !== id));
      if (to < 0) {
        if (stripped.filter(t => t.length > 0).length >= 4) return current;
        return normalize([[id], ...stripped]);
      }
      if (to >= stripped.length) {
        if (stripped.filter(t => t.length > 0).length >= 4) return current;
        return normalize([...stripped, [id]]);
      }
      stripped[to] = [...stripped[to]!, id];
      return normalize(stripped);
    });
  };

  if (!ready.length && !savedTiers.length) {
    return <SettingsRow label="Pool order" hint="Sign in at least one account above to set your priority order." />;
  }

  return <View>
    <SettingsRow label="Pool order"
      hint={savedTiers.length
        ? savedTiers.map((tier, i) => `Tier ${i + 1}: ${tier.map(labelOf).join(", ")}`).join(" → ")
        : "Using default order across all ready accounts. Add accounts below to set priority tiers."} />
    {tiers.map((tier, tierIndex) => <View key={`tier-${tierIndex}`}>
      {tier.map(id => <View key={id}>
        <SettingsRow label={`Tier ${tierIndex + 1} · ${labelOf(id)}`} />
        <SettingsAction label={`Move ${labelOf(id)} to higher priority`} actionLabel={`Move ${labelOf(id)} up`}
          disabled={locked || (tierIndex === 0 && tier.length === 1)}
          onPress={() => moveTier(id, -1)} />
        <SettingsAction label={`Move ${labelOf(id)} to lower priority`} actionLabel={`Move ${labelOf(id)} down`}
          disabled={locked || (tierIndex === tiers.length - 1 && (tier.length === 1 || tiers.length >= 4))}
          onPress={() => moveTier(id, 1)} />
        <SettingsAction label={`Remove ${labelOf(id)} from pool order`} actionLabel={`Remove ${labelOf(id)}`}
          disabled={locked} onPress={() => removeAccount(id)} />
      </View>)}
    </View>)}
    {available.length > 0 && <SettingsSelect label="Add account to pool order" value={adding} disabled={locked}
      options={[{ label: "Choose a ready account", value: "" }, ...available.map((a: HostedAccount) => ({
        label: `${providerLabel(a.provider)} · ${a.alias}`, value: a.id,
      }))]}
      onValueChange={addAccount} />}
    <SettingsAction label="Save priority tiers for automatic routing." actionLabel="Save pool order"
      disabled={locked || !changed || !accounts.revision}
      onPress={() => !locked && changed && accounts.revision && void perform(async () => {
        const result = await savePool({ targetRevision, revision: accounts.revision, tiers });
        if (!active.current) return;
        onUpdated(result);
        setNotice({ message: tiers.length ? "Pool order saved." : "Pool order cleared.", error: false });
      }, error => setNotice({ message: message(error, "Could not save pool order."), error: true }))} />
    {tiers.length > 0 && <SettingsAction label="Clear custom pool order and use default rotation." actionLabel="Clear pool order"
      disabled={locked} onPress={() => setTiers([])} />}
    <Announce notice={notice} label="Pool order" />
  </View>;
}
