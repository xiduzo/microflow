import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { Loader2, Trash2, WaypointsIcon } from "lucide-react";

import { trpc } from "@/lib/trpc";
import { flowRemovalEdits, invalidateFlowLists, markDeletedFlowStale } from "@/lib/flow-cache";
import { applyOptimistic, rollback } from "@/lib/optimistic";
import { purgeCachedFlow } from "@/session";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/ui/alert-dialog";
import { Button } from "@/ui/button";
import { toast } from "sonner";
import { useForm } from "@tanstack/react-form";
import { InputGroupAddon } from "@/ui/input-group";
import { Field, FieldLabel } from "@/ui/field";
import { InputGroup, InputGroupInput } from "@/ui/input-group";

type Props = {
  flow: { id: string; name: string };
  trigger?: React.ReactElement;
  onSuccess?: () => void;
  /** Controlled open state (when used without a trigger) */
  open?: boolean;
  /** Controlled open state callback */
  onOpenChange?: (open: boolean) => void;
};

export function DeleteFlowDialog({ flow, trigger, onSuccess, open: controlledOpen, onOpenChange }: Props) {
  const [internalOpen, setInternalOpen] = useState(false);
  const isControlled = controlledOpen !== undefined;
  const open = isControlled ? controlledOpen : internalOpen;
  const setOpen = isControlled ? (v: boolean) => onOpenChange?.(v) : setInternalOpen;
  const queryClient = useQueryClient();
  const navigate = useNavigate();

  const form = useForm({
    defaultValues: {
      name: "",
    }
  });

  const deleteMutation = useMutation(
    trpc.flow.delete.mutationOptions({
      // The flow leaves every list at once. On the overview that also takes
      // this dialog away with its card; the callbacks below still run.
      onMutate: ({ id }) => applyOptimistic(queryClient, flowRemovalEdits(id)),
      onError: (error, _variables, snapshot) => {
        rollback(queryClient, snapshot);
        toast.error("Failed to delete flow", { description: error.message });
      },
      onSettled: () => {
        void invalidateFlowLists(queryClient);
      },
      onSuccess: (result) => {
        // Nobody on this device keeps a copy of a flow that no longer exists.
        void purgeCachedFlow(result.id);
        // Its cached `flow.get` and `flow.getMeta` are asked again if it is reopened.
        markDeletedFlowStale(queryClient, result.id);
        setOpen(false);
        form.reset();
        navigate({ to: "/" });
        toast.success("Flow deleted", {
          description: `${result.name} has been deleted`,
        });
        onSuccess?.();
      },
    })
  );

  return (
    <AlertDialog open={open} onOpenChange={v => {
      setOpen(v);
      if (v) return
      form.reset();
    }}>
      {trigger && (
        <AlertDialogTrigger
          render={trigger}
        />
      )}
      <form>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>Delete "{flow.name}"?</AlertDialogTitle>
            <AlertDialogDescription>
              This action cannot be undone. This will permanently delete the flow
              and remove all collaborators.
            </AlertDialogDescription>
          </AlertDialogHeader>
          <section className="flex justify-end">
            <form.Field name="name" >
              {(field) => (
                <Field>
                  <FieldLabel htmlFor={field.name + "-delete"}>
                    Type "<strong className="inline-block -mx-1.5">{flow.name}</strong>" to confirm deletion
                  </FieldLabel>
                  <InputGroup>
                    <InputGroupInput
                      id={field.name + "-delete"}
                      name={field.name}
                      placeholder={flow.name}
                      value={field.state.value}
                      onBlur={field.handleBlur}
                      onChange={(e) => field.handleChange(e.target.value)}
                      required
                    />
                    <InputGroupAddon>
                      <WaypointsIcon />
                    </InputGroupAddon>
                  </InputGroup>
                  {/* <FieldError errors={field.state.meta.errors} /> */}
                </Field>
              )}
            </form.Field>
          </section>
          <AlertDialogFooter>
            <AlertDialogCancel>Cancel</AlertDialogCancel>
            <form.Subscribe
              selector={(state) => state.values.name}
              children={(typedName) => (
                <AlertDialogAction
                  onClick={() => deleteMutation.mutate({ id: flow.id })}
                  disabled={
                    deleteMutation.isPending || typedName !== flow.name
                  }
                  className="bg-destructive text-destructive-foreground hover:bg-destructive/90"
                >
                  {deleteMutation.isPending && (
                    <Loader2 className="size-4 mr-2 animate-spin" />
                  )}
                  Delete
                </AlertDialogAction>
              )}
            />
          </AlertDialogFooter>
        </AlertDialogContent>
      </form>
    </AlertDialog>
  );
}
