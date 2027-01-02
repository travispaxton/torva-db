class CheckAvatar(BeforeInsert[User], BeforeUpdate[User]):
    def before_insert(self, new: list[User]) -> None:
        for user in new:
            self.check(user)

    def before_update(self, changes: list[Change[User]]) -> None:
        for change in changes:
            self.check(change.new)

    def check(self, user: User) -> None:
        avatar = user.avatar
        if avatar is not None and not avatar.startswith(b"\x89PNG\r\n\x1a\n"):
            user.add_error("the avatar must be a PNG")
