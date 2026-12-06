import { useEffect, useRef, useState, type ClipboardEvent, type DragEvent, type KeyboardEvent } from "react";
import { ArrowUpIcon, ImagePlusIcon, XIcon } from "lucide-react";
import { Button } from "@/components/ui/button";
import { describeError, uploadImage } from "@/lib/api";

export const MAX_MESSAGE = 16000;
const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

// Desktop: Enter sends, Shift+Enter inserts a newline. Coarse pointers (phones/tablets)
// keep Enter as newline and rely on the explicit send button. IME composition never sends.
const coarse = () => window.matchMedia("(pointer: coarse)").matches;

type Attachment = { id: string; file: File; url: string };

export function Composer({ project, draft, onDraft, onSend, disabled, busy, placeholder, autoFocus }: {
  project: string;
  draft: string;
  onDraft: (value: string) => void;
  onSend: (text: string) => void;
  disabled?: boolean;
  busy?: boolean;
  placeholder?: string;
  autoFocus?: boolean;
}) {
  const ref = useRef<HTMLTextAreaElement>(null);
  const picker = useRef<HTMLInputElement>(null);
  const [touch] = useState(coarse);
  const [images, setImages] = useState<Attachment[]>([]);
  const [uploading, setUploading] = useState(false);
  const [error, setError] = useState("");
  const [dragging, setDragging] = useState(false);
  const hasContent = draft.trim().length > 0 || images.length > 0;
  const canSend = !disabled && !busy && !uploading && hasContent && draft.length <= MAX_MESSAGE;

  useEffect(() => {
    if (autoFocus && !touch) ref.current?.focus();
  }, [autoFocus, touch]);

  const addFiles = (files: Iterable<File>) => {
    const list = [...files].filter((file) => file.type.startsWith("image/"));
    const tooBig = list.filter((file) => file.size > MAX_IMAGE_BYTES);
    setError(tooBig.length ? `Imaginile peste 10 MB au fost ignorate: ${tooBig.map((f) => f.name).join(", ")}` : "");
    const added = list.filter((file) => file.size <= MAX_IMAGE_BYTES)
      .map((file) => ({ id: crypto.randomUUID(), file, url: URL.createObjectURL(file) }));
    if (added.length) setImages((current) => [...current, ...added]);
    return list.length > 0;
  };

  const remove = (id: string) => setImages((current) => {
    const gone = current.find((image) => image.id === id);
    if (gone) URL.revokeObjectURL(gone.url);
    return current.filter((image) => image.id !== id);
  });

  const submit = async () => {
    if (!canSend) return;
    let paths: string[] = [];
    if (images.length) {
      setUploading(true);
      setError("");
      try {
        paths = await Promise.all(images.map((image) => uploadImage(project, image.file)));
      } catch (failure) {
        setError(`Imaginile nu s-au încărcat: ${describeError(failure)}`);
        return;
      } finally {
        setUploading(false);
      }
    }
    const text = [draft.trim(), ...paths.map((path) => `[Imagine atașată: ${path}]`)].filter(Boolean).join("\n");
    images.forEach((image) => URL.revokeObjectURL(image.url));
    setImages([]);
    onSend(text);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key !== "Enter" || event.shiftKey || event.nativeEvent.isComposing || touch) return;
    event.preventDefault();
    void submit();
  };

  const onPaste = (event: ClipboardEvent<HTMLTextAreaElement>) => {
    if (addFiles(event.clipboardData.files)) event.preventDefault();
  };

  const hasFiles = (event: DragEvent) => event.dataTransfer.types.includes("Files");
  const onDrop = (event: DragEvent<HTMLFormElement>) => {
    setDragging(false);
    if (!hasFiles(event) || disabled) return;
    event.preventDefault();
    addFiles(event.dataTransfer.files);
  };

  return (
    <form
      className={`border-t border-border bg-background px-3 pt-2 pb-[max(0.5rem,env(safe-area-inset-bottom))] ${dragging ? "bg-muted ring-2 ring-inset ring-ring/60" : ""}`}
      onSubmit={(event) => { event.preventDefault(); void submit(); }}
      onDragOver={(event) => { if (hasFiles(event) && !disabled) { event.preventDefault(); setDragging(true); } }}
      onDragLeave={(event) => { if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setDragging(false); }}
      onDrop={onDrop}
      aria-label="Trimite un mesaj agentului"
    >
      {images.length > 0 && (
        <ul className="mb-1 flex gap-2 overflow-x-auto pt-2 pr-2" aria-label="Imagini atașate">
          {images.map((image) => (
            <li key={image.id} className="relative shrink-0">
              <img src={image.url} alt={image.file.name} className="size-16 rounded-lg border border-border object-cover" />
              <button type="button" onClick={() => remove(image.id)} aria-label={`Elimină ${image.file.name}`}
                className="absolute -top-1.5 -right-1.5 grid size-6 place-items-center rounded-full bg-foreground text-background">
                <XIcon aria-hidden className="size-3.5" />
              </button>
            </li>
          ))}
        </ul>
      )}
      {error && <p role="alert" className="mb-2 text-xs text-destructive">{error}</p>}
      <div className="flex items-end gap-2">
        <input ref={picker} type="file" accept="image/*" multiple hidden aria-label="Alege imagini"
          onChange={(event) => { addFiles(event.target.files ?? []); event.target.value = ""; }} />
        <Button type="button" variant="ghost" size="icon-lg" aria-label="Atașează imagini" disabled={disabled || uploading}
          onClick={() => picker.current?.click()} className="size-11 shrink-0 rounded-full">
          <ImagePlusIcon aria-hidden className="size-5" />
        </Button>
        <label className="sr-only" htmlFor="composer">Mesaj către agent</label>
        <textarea
          id="composer"
          ref={ref}
          value={draft}
          onChange={(event) => onDraft(event.target.value)}
          onKeyDown={onKeyDown}
          onPaste={onPaste}
          disabled={disabled}
          rows={1}
          maxLength={MAX_MESSAGE}
          placeholder={placeholder ?? (touch ? "Scrie un mesaj…" : "Scrie un mesaj… (Enter trimite, Shift+Enter rând nou)")}
          enterKeyHint={touch ? "enter" : "send"}
          autoCapitalize="sentences"
          className="field-sizing-content max-h-40 min-h-11 w-full flex-1 resize-none rounded-xl border border-input bg-white px-3.5 py-2.5 text-base leading-relaxed text-black outline-none placeholder:text-neutral-500 focus-visible:border-ring focus-visible:ring-2 focus-visible:ring-ring/60 disabled:opacity-60"
        />
        <Button type="submit" size="icon-lg" aria-label="Trimite" aria-busy={uploading} disabled={!canSend} className="size-11 shrink-0 rounded-full">
          <ArrowUpIcon aria-hidden className="size-5" />
        </Button>
      </div>
    </form>
  );
}
