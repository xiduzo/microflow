import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { Loader2, Plus } from "lucide-react";

import { trpc } from "@/lib/trpc";
import { invalidateFlowLists, seedCreatedFlow } from "@/lib/flow-cache";
import { authClient } from "@/account/auth-client";
import { useActiveFlowStore } from "@/flows/active-flow";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/ui/dialog";
import { Button } from "@/ui/button";
import { cn } from "@/ui/utils";
import { FLOW_COLORS, randomFlowColor } from "@/flows/flow-colors";
import { useForm } from "@tanstack/react-form";
import { Field, FieldError, FieldGroup, FieldLabel } from "@/ui/field";
import { InputGroup, InputGroupInput } from "@/ui/input-group";
import { toast } from "sonner";
import { track } from "@/lib/analytics";

type Props = {
  trigger?: React.ReactElement;
  onSuccess?: (flowId: string) => void;
  open?: boolean;
  onOpenChange?: (open: boolean) => void;
};

export function CreateFlowDialog({ trigger, onSuccess, open: controlledOpen, onOpenChange: controlledOnOpenChange }: Props) {
  const form = useForm({
    defaultValues: {
      name: "",
      color: randomFlowColor(),
    },
    onSubmit: ({ value }) => createMutation.mutate(value),
  });

  const [internalOpen, setInternalOpen] = useState(false);
  const open = controlledOpen ?? internalOpen;
  const setOpen = controlledOnOpenChange ?? setInternalOpen;
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const setActiveFlowId = useActiveFlowStore((s) => s.setActiveFlowId);
  const { data: session } = authClient.useSession();
  const isSignedIn = !!session?.user;

  // flow.create is a protected procedure — bounce signed-out visitors to
  // sign-in instead of letting them fill in a form that 401s on submit.
  const requestOpen = (next: boolean) => {
    if (next && !isSignedIn) {
      navigate({ to: "/login", search: { redirect: window.location.pathname } });
      return;
    }
    setOpen(next);
    if (!next) form.reset();
  };

  const createMutation = useMutation(trpc.flow.create.mutationOptions({
    onSuccess: (result, variables) => {
      track("flow_created");
      toast.success("Flow created", {
        description: `${result.name} has been created`,
      });
      // The new flow is listed at once; the refetch then confirms it.
      seedCreatedFlow(queryClient, { ...result, color: variables.color });
      void invalidateFlowLists(queryClient);
      setActiveFlowId(result.id);
      setOpen(false);
      form.reset();
      navigate({ to: "/flow/$flowId/graph", params: { flowId: result.id } });
    },
    // The dialog stays open with what was typed, so the user can try again.
    onError: (error) => {
      toast.error("Failed to create flow", { description: error.message });
    },
  }));

  return (
    <Dialog open={open && isSignedIn} onOpenChange={requestOpen}>
      {trigger && (
        <DialogTrigger render={trigger} />
      )}
      <DialogContent>
        <form onSubmit={e => {
          e.preventDefault();
          e.stopPropagation();
          form.handleSubmit();
        }}>
          <DialogHeader>
            <DialogTitle>Create new flow</DialogTitle>
            <DialogDescription>
              Create a flow to sync across devices and collaborate with others.
            </DialogDescription>
          </DialogHeader>
          <FieldGroup className="gap-3 py-6">
            <form.Field name="name">
              {(field) => (
                <Field>
                  <FieldLabel htmlFor={field.name}>Purpose of this flow</FieldLabel>
                  <InputGroup>
                    <InputGroupInput
                      id={field.name}
                      name={field.name}
                      placeholder="My awesome flow"
                      value={field.state.value}
                      onBlur={field.handleBlur}
                      onChange={(e) => field.handleChange(e.target.value)}
                      required
                    />
                  </InputGroup>
                  <FieldError errors={field.state.meta.errors} />
                </Field>
              )}
            </form.Field>
            <form.Field name="color">
              {(field) => (
                <Field>
                  <FieldLabel htmlFor={field.name}>Quick identifier</FieldLabel>
                  <div className="flex flex-wrap gap-2">
                    {FLOW_COLORS.map((color) => (
                      <button
                        key={color}
                        type="button"
                        className={cn(
                          "w-8 h-8 rounded-full transition-all",
                          field.state.value === color
                            ? "ring-2 ring-offset-2 ring-offset-background ring-primary scale-110"
                            : "hover:scale-105 hover:ring-1 hover:ring-offset-2 hover:ring-offset-background/5 hover:ring-primary/5"
                        )}
                        style={{ backgroundColor: color }}
                        onClick={() => field.handleChange(color as typeof field.state.value)}
                      />
                    ))}
                  </div>
                </Field>
              )}
            </form.Field>
          </FieldGroup>
          <DialogFooter>
            <Button variant="outline" onClick={() => setOpen(false)}>
              Cancel
            </Button>
            <form.Subscribe
              children={() => (
                <Button type="submit" disabled={!form.state.isValid || createMutation.isPending}>
                  {createMutation.isPending && <Loader2 className="size-4 mr-2 animate-spin" />}
                  Create
                </Button>
              )}
            />
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
