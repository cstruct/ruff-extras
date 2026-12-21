import httpx


async def fetch_rates(url):
    async with httpx.AsyncClient() as client:
        return (await client.get(url)).json()
