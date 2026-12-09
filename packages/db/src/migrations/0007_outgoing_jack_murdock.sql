ALTER TABLE "flow" ADD COLUMN "preview" json;--> statement-breakpoint
ALTER TABLE "flow" ADD COLUMN "preview_at" timestamp;--> statement-breakpoint
CREATE INDEX "flow_forkedFromId_idx" ON "flow" USING btree ("forked_from_id");