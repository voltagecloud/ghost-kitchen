/** Consent belongs to one pending dedicated login, even across missed polls. */
export function loginConsent(ready: boolean, currentId: string | null, confirmedId: string | null): boolean {
  return ready && currentId !== null && confirmedId === currentId;
}
