from fastapi.testclient import TestClient


class ApiClient(TestClient):
    def create_order(self):
        return self.post("/v1/api/orders/")
