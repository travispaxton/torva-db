from torva_db.classes import Text


class TidyOrder(BeforeInsert[Order], BeforeUpdate[Order]):
    def before_insert(self, new: list[Order]) -> None:
        for order in new:
            self.tidy(order)

    def before_update(self, changes: list[Change[Order]]) -> None:
        for change in changes:
            self.tidy(change.new)

    def tidy(self, order: Order) -> None:
        if order.price <= 0:
            order.add_error("the price must be above zero")
        order.product = Text.tidied(order.product)
        note = order.note
        if note is not None:
            note = Text.tidied(note)
            if note == "":
                note = None
        order.note = note
