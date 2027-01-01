class LogOrders(AfterInsert[Order], AfterUpdate[Order], AfterDelete[Order]):
    def after_insert(self, new: list[Order]) -> None:
        lines: list[OrderLog] = []
        for order in new:
            line = OrderLog(order_id=order.id, event="insert", new_price=order.price)
            lines.append(line)
        Database.insert(lines)

    def after_update(self, changes: list[Change[Order]]) -> None:
        lines: list[OrderLog] = []
        for change in changes:
            old = change.old
            new = change.new
            if old.price != new.price:
                line = OrderLog(
                    order_id=new.id,
                    event="update",
                    old_price=old.price,
                    new_price=new.price,
                )
                lines.append(line)
        Database.insert(lines)

    def after_delete(self, old: list[Order]) -> None:
        lines: list[OrderLog] = []
        for order in old:
            line = OrderLog(order_id=order.id, event="delete", old_price=order.price)
            lines.append(line)
        Database.insert(lines)
