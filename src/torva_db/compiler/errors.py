class CompileError(Exception):
    def __init__(self, message: str, position: tuple[int, int]):
        super().__init__(message)
        self.position = position
