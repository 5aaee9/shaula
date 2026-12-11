import type { FormEvent, ReactNode } from "react";
import { LoaderCircle, Save } from "lucide-react";
import type { ProfileChoices } from "@/lib/profile-choice";
import type { RunnerBackend } from "@/lib/runner-backend";
import type { FleetInputs } from "@/lib/use-fleet-inputs";
import type { FleetPlacementDraft } from "@/lib/use-fleet-placement";
import { FleetTemplateInputs } from "./fleet-template-inputs";
import { FleetTemplateSelection } from "./fleet-template-selection";
import { TemplatePoolEditor } from "./template-pool-editor";
import { Button } from "./ui/button";
import { Frame, FrameFooter, FramePanel } from "./ui/frame";
import { Input } from "./ui/input";
import { ErrorNotice, Field } from "./status";

/** The page section, disabled-while-busy fieldset and action bar shared by every fleet form. */
export function FleetFormFrame({
  fleetKey,
  editing,
  busy,
  error,
  canSubmit,
  onClose,
  onSubmit,
  children,
}: {
  fleetKey: string;
  editing: boolean;
  busy: boolean;
  error: unknown;
  canSubmit: boolean;
  onClose: () => void;
  onSubmit: (event: FormEvent) => void;
  children: ReactNode;
}) {
  return (
    <section
      aria-label={editing ? `Edit ${fleetKey}` : "Create fleet"}
      className="mx-auto w-full max-w-5xl"
    >
      <form onSubmit={onSubmit}>
        <Frame>
          <FramePanel className="p-6">
            <fieldset disabled={busy} className="form-stack">
              {children}
            </fieldset>
            {error !== null && <ErrorNotice error={error} />}
          </FramePanel>
          <FrameFooter className="justify-end px-3 py-2">
            <Button type="button" variant="outline" disabled={busy} onClick={onClose}>
              Cancel
            </Button>
            <Button type="submit" disabled={busy || !canSubmit}>
              {busy ? <LoaderCircle className="animate-spin" /> : <Save />}
              {editing ? "Save changes" : "Create fleet"}
            </Button>
          </FrameFooter>
        </Frame>
      </form>
    </section>
  );
}

/** One form stage: a quiet left rail that names the facet, beside its controls. */
export function FleetStage({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="grid grid-cols-1 gap-4 border-t pt-6 first:border-t-0 first:pt-0 sm:grid-cols-[11rem_1fr] sm:gap-6">
      <div className="min-w-0">
        <h2 className="text-sm font-medium">{title}</h2>
      </div>
      <div className="form-stack min-w-0">{children}</div>
    </section>
  );
}

export function RunnerCountField({
  label,
  value,
  disabled,
  onChange,
}: {
  label: string;
  value: number;
  disabled?: boolean;
  onChange: (value: number) => void;
}) {
  return (
    <Field label={label}>
      <Input
        required
        disabled={disabled}
        type="number"
        min={0}
        step={1}
        value={value}
        onChange={(event) => onChange(Number(event.target.value))}
      />
    </Field>
  );
}

/** The controls for the chosen placement; the shared-pool picker differs per provider. */
export function PlacementControls({
  draft,
  editor,
  templates,
  backend,
  sharedPool,
}: {
  draft: FleetPlacementDraft;
  editor: FleetInputs;
  templates: ProfileChoices;
  backend?: RunnerBackend;
  sharedPool: ReactNode;
}) {
  const { placement, pool, setPool } = draft;
  if (placement === "single")
    return (
      <>
        <FleetTemplateSelection editor={editor} templates={templates} />
        <FleetTemplateInputs editor={editor} />
      </>
    );
  if (placement === "pool")
    return (
      <TemplatePoolEditor
        members={pool.members}
        setMembers={(members) => setPool({ ...pool, members })}
        failurePolicy={pool.failure_policy}
        setFailurePolicy={(failure_policy) => setPool({ ...pool, failure_policy })}
        canRead={editor.canRead}
        backend={backend}
      />
    );
  return sharedPool;
}
