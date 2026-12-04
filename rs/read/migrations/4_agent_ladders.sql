-- A supply ladder groups drafts by one identifier. A supply template is an
-- existing ask order of the supplier; a draft names it, and confirm copies the
-- supplier data from it. Existing drafts keep both columns null.
ALTER TABLE public.order_drafts
    ADD COLUMN ladder_id uuid,
    ADD COLUMN template_order_id uuid REFERENCES public.orderbook_orders(id);
CREATE INDEX order_drafts_ladder_id_idx ON public.order_drafts(ladder_id) WHERE ladder_id IS NOT NULL;
