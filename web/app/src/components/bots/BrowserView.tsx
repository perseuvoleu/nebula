// Placeholder until the Browser worker lands the live view; that worker owns this file.
export function BrowserView({ botId }: { botId: string }) {
  return (
    <p data-bot={botId} className="p-4 text-ui text-muted-foreground">
      Live view-ul browserului botului vine în curând.
    </p>
  );
}
