class Text:
    @staticmethod
    def tidied(text: str) -> str:
        return " ".join(text.split())
