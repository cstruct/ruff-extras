import httpx


class ApiClient(httpx.AsyncClient):
    """A client sending its requests to an application in the process."""

    def __init__(self, app, token=None):
        super().__init__(transport=httpx.ASGITransport(app=app), base_url="http://testserver")
        self._app = app
        if token is not None:
            self.headers["authorization"] = f"Bearer {token}"

    def with_token(self, token: str) -> "ApiClient":
        return ApiClient(self._app, token)
