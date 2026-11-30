import { useEffect, useState } from "react";
import { BellIcon, BellRingIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { pushSubscribe, pushVapid } from "@/lib/bots";
import { applicationServerKey } from "@/lib/push";

type PushState = "checking" | "no-worker" | "unsupported" | "off" | "on" | "denied";

const NOTE: Partial<Record<PushState, string>> = {
  "no-worker": "Push indisponibil aici: nu rulează niciun service worker (există doar în build-ul servit pe HTTPS).",
  unsupported: "Browserul acesta nu suportă notificări push.",
  denied: "Notificările sunt blocate din setările browserului.",
};

/** Subscribes this browser to web-push through the page's existing service worker; never registers one itself. */
export function PushOptIn() {
  const [state, setState] = useState<PushState>("checking");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    (async () => {
      if (!("serviceWorker" in navigator)) return "no-worker" as const;
      const registration = await navigator.serviceWorker.getRegistration();
      if (!registration) return "no-worker" as const;
      if (!("PushManager" in window) || !("Notification" in window)) return "unsupported" as const;
      if (Notification.permission === "denied") return "denied" as const;
      return (await registration.pushManager.getSubscription()) ? "on" as const : "off" as const;
    })().then((s) => { if (!cancelled) setState(s); }).catch(() => { if (!cancelled) setState("no-worker"); });
    return () => { cancelled = true; };
  }, []);

  const subscribe = async () => {
    setBusy(true); setError(null);
    try {
      if (await Notification.requestPermission() !== "granted") { setState("denied"); return; }
      const registration = await navigator.serviceWorker.ready;
      const { publicKey } = await pushVapid();
      const subscription = await registration.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: applicationServerKey(publicKey) });
      const json = subscription.toJSON();
      try {
        await pushSubscribe({ endpoint: subscription.endpoint, keys: json.keys });
      } catch (failure) {
        await subscription.unsubscribe();
        throw failure;
      }
      setState("on");
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : String(failure));
    } finally {
      setBusy(false);
    }
  };

  if (state === "checking") return null;
  if (NOTE[state]) return <p role="status" className="text-[10.5px] text-dim">{NOTE[state]}</p>;
  return (
    <span className="inline-flex items-center gap-2">
      {state === "on" ? (
        <span className="inline-flex items-center gap-1 text-[10.5px] text-ok"><BellRingIcon className="size-3" />Push activ pe acest dispozitiv</span>
      ) : (
        <Button type="button" size="xs" variant="outline" onClick={() => void subscribe()} disabled={busy}>
          <BellIcon />{busy ? "Se activează…" : "Activează push pe acest dispozitiv"}
        </Button>
      )}
      {error && <span role="alert" className="text-[10.5px] text-err">{error}</span>}
    </span>
  );
}
