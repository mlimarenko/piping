import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Plus, Trash2, UserCheck, Users } from "lucide-react";
import { usePermissions } from "@/shared/auth/permissionsContext";
import { Badge } from "@/shared/ui-primitives/badge";
import { Button } from "@/shared/ui-primitives/button";
import { Input } from "@/shared/ui-primitives/input";
import {
  addObjectContact,
  deleteObjectContact,
  getObjectResponsibility,
  setObjectOwner,
  type ContactPriority,
} from "../../objectResponsibility";

interface ObjectResponsibilityPanelProps {
  objectType: string;
  objectId: string;
}

export default function ObjectResponsibilityPanel({
  objectType,
  objectId,
}: Readonly<ObjectResponsibilityPanelProps>) {
  const { can } = usePermissions();
  const queryClient = useQueryClient();
  const canEdit = can("UPDATE", "INVENTORY");

  const [editingOwner, setEditingOwner] = useState(false);
  const [ownerIdInput, setOwnerIdInput] = useState("");
  const [addingContact, setAddingContact] = useState(false);
  const [contactIdInput, setContactIdInput] = useState("");
  const [roleIdInput, setRoleIdInput] = useState("");
  const [priority, setPriority] = useState<ContactPriority>("primary");

  const queryKey = ["inventory-object-responsibility", objectType, objectId];
  const respQuery = useQuery({
    queryKey,
    queryFn: () => getObjectResponsibility(objectType, objectId),
  });

  const invalidate = () => queryClient.invalidateQueries({ queryKey });

  const ownerMutation = useMutation({
    mutationFn: (ownerId: string | null) =>
      setObjectOwner({
        object_type: objectType,
        object_id: objectId,
        owner_id: ownerId,
      }),
    onSuccess: async () => {
      setEditingOwner(false);
      await invalidate();
    },
  });

  const addContactMutation = useMutation({
    mutationFn: () =>
      addObjectContact({
        object_type: objectType,
        object_id: objectId,
        contact_id: contactIdInput.trim(),
        role_id: roleIdInput.trim() || null,
        priority,
      }),
    onSuccess: async () => {
      setAddingContact(false);
      setContactIdInput("");
      setRoleIdInput("");
      setPriority("primary");
      await invalidate();
    },
  });

  const deleteContactMutation = useMutation({
    mutationFn: (id: string) => deleteObjectContact(id),
    onSuccess: async () => {
      await invalidate();
    },
  });

  const data = respQuery.data;
  const contacts = data?.contacts ?? [];

  return (
    <section
      className="flex flex-col gap-3 rounded-lg border border-border bg-card p-4"
      aria-label="Ownership and Contacts"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <Users className="size-4 text-muted-foreground" aria-hidden="true" />
          <h2 className="text-base font-semibold">Ownership &amp; Contacts</h2>
          <Badge variant="secondary">{contacts.length}</Badge>
        </div>
        {canEdit && !addingContact && (
          <Button
            type="button"
            size="sm"
            variant="outline"
            onClick={() => setAddingContact(true)}
          >
            <Plus className="size-3.5" />
            Assign contact
          </Button>
        )}
      </div>

      {respQuery.isPending && (
        <p className="text-xs text-muted-foreground">
          Loading ownership and contacts...
        </p>
      )}

      {respQuery.isError && (
        <div
          role="alert"
          className="rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-xs text-destructive"
        >
          Failed to load ownership and contact assignments.
        </div>
      )}

      {data?.supports_owner && (
        <div className="flex flex-col gap-2 rounded-md border border-border bg-muted/20 p-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2 text-sm">
              <UserCheck
                className="size-4 text-muted-foreground"
                aria-hidden="true"
              />
              <span className="font-medium">Owner:</span>
              {data.owner ? (
                <>
                  <span>{data.owner.name}</span>
                  {data.owner.group_name && (
                    <Badge variant="outline">{data.owner.group_name}</Badge>
                  )}
                </>
              ) : (
                <span className="text-muted-foreground">Unassigned</span>
              )}
            </div>
            {canEdit && !editingOwner && (
              <Button
                type="button"
                size="sm"
                variant="ghost"
                onClick={() => {
                  setOwnerIdInput(data.owner?.id ?? "");
                  setEditingOwner(true);
                }}
              >
                Change owner
              </Button>
            )}
          </div>

          {editingOwner && (
            <form
              onSubmit={(event) => {
                event.preventDefault();
                ownerMutation.mutate(ownerIdInput.trim() || null);
              }}
              className="flex flex-wrap items-center gap-2"
              aria-label="Owner assignment editor"
            >
              <Input
                aria-label="Owner ID"
                value={ownerIdInput}
                onChange={(event) => setOwnerIdInput(event.target.value)}
                placeholder="Owner UUID (blank to clear)"
                className="max-w-xs"
              />
              <Button
                type="submit"
                size="sm"
                disabled={ownerMutation.isPending}
              >
                Save owner
              </Button>
              <Button
                type="button"
                size="sm"
                variant="ghost"
                onClick={() => setEditingOwner(false)}
              >
                Cancel
              </Button>
            </form>
          )}
        </div>
      )}

      {addingContact && (
        <form
          onSubmit={(event) => {
            event.preventDefault();
            if (!contactIdInput.trim()) return;
            addContactMutation.mutate();
          }}
          className="grid grid-cols-1 gap-2.5 rounded-md border border-border bg-muted/30 p-3 sm:grid-cols-3"
          aria-label="Contact assignment editor"
        >
          <label className="flex flex-col gap-1 text-xs font-medium">
            <span>Contact ID</span>
            <Input
              value={contactIdInput}
              onChange={(event) => setContactIdInput(event.target.value)}
              placeholder="Contact UUID"
              required
            />
          </label>
          <label className="flex flex-col gap-1 text-xs font-medium">
            <span>Contact Role ID (optional)</span>
            <Input
              value={roleIdInput}
              onChange={(event) => setRoleIdInput(event.target.value)}
              placeholder="Role UUID"
            />
          </label>
          <label className="flex flex-col gap-1 text-xs font-medium">
            <span>Priority</span>
            <select
              aria-label="Contact priority"
              className="h-9 rounded-md border border-input bg-background px-2.5 text-sm text-foreground"
              value={priority}
              onChange={(event) =>
                setPriority(event.target.value as ContactPriority)
              }
            >
              <option value="primary">Primary</option>
              <option value="secondary">Secondary</option>
              <option value="tertiary">Tertiary</option>
              <option value="inactive">Inactive</option>
            </select>
          </label>
          <div className="flex justify-end gap-2 sm:col-span-3">
            <Button
              type="button"
              size="sm"
              variant="ghost"
              onClick={() => setAddingContact(false)}
            >
              Cancel
            </Button>
            <Button
              type="submit"
              size="sm"
              disabled={addContactMutation.isPending}
            >
              Save contact
            </Button>
          </div>
        </form>
      )}

      {!respQuery.isPending && !respQuery.isError && contacts.length === 0 && (
        <p className="text-xs text-muted-foreground">
          No contacts assigned to this object.
        </p>
      )}

      {contacts.length > 0 && (
        <ul className="flex flex-col gap-2">
          {contacts.map((contact) => (
            <li
              key={contact.id}
              className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-border bg-background p-2.5 text-sm"
            >
              <div className="flex flex-wrap items-center gap-2">
                <span className="font-medium">{contact.contact_name}</span>
                {contact.role_name && (
                  <Badge variant="outline">{contact.role_name}</Badge>
                )}
                {contact.priority && (
                  <Badge variant="secondary">{contact.priority}</Badge>
                )}
                {contact.contact_email && (
                  <span className="text-xs text-muted-foreground">
                    {contact.contact_email}
                  </span>
                )}
              </div>
              {canEdit && (
                <Button
                  type="button"
                  size="sm"
                  variant="ghost"
                  aria-label={`Remove ${contact.contact_name}`}
                  disabled={deleteContactMutation.isPending}
                  onClick={() => deleteContactMutation.mutate(contact.id)}
                >
                  <Trash2 className="size-3.5" />
                </Button>
              )}
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
