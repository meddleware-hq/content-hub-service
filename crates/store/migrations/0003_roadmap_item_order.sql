-- content-hub schema, version 3: the order of a phase's items on the public roadmap.
--
-- Before this, the public views listed a phase's items by `updated_at` and then the random `public_id`, so items a seed
-- import wrote in one transaction appeared in an order nobody chose (FU-0366 in the platform workspace). An item now has
-- a position within its phase: the seed import numbers each phase's items 1, 2, ... in the order of the seed file, and
-- the console may set it on an item. Items written before this migration keep 0 and their old relative order.

-- The position within the phase. Not unique, so two items can share one (the tie keeps the old order) and reordering
-- never needs a deferred constraint; never negative.
ALTER TABLE hub.roadmap_items
  ADD COLUMN sort_order integer NOT NULL DEFAULT 0 CHECK (sort_order >= 0);

-- The public view gains the position so the public queries can order by it. CREATE OR REPLACE may only append columns,
-- so it is last; the rest of the definition is unchanged from version 1 (the grants and the owner are kept). A position
-- says nothing about anyone and nothing about internal planning beyond the order the public already sees.
CREATE OR REPLACE VIEW public.public_v1_items WITH (security_barrier = true) AS
SELECT i.public_id,
       p.public_id                         AS phase_public_id,
       i.public_title                      AS title,
       i.public_description                AS description,
       i.status,
       i.public_due_at                     AS due_at,
       (i.visible_human AND p.visible_human) AS visible_human,
       (i.visible_bot AND p.visible_bot)     AS visible_bot,
       i.updated_at,
       i.sort_order
  FROM hub.roadmap_items i
  JOIN hub.roadmap_phases p ON p.id = i.phase_id
 WHERE (i.visible_human AND p.visible_human) OR (i.visible_bot AND p.visible_bot);
