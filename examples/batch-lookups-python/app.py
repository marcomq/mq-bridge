"""FastAPI and GraphQL, each customer fetched through one awaited call, batched by mq-bridge."""
from contextlib import asynccontextmanager
from typing import Optional

import asyncpg
import strawberry
from fastapi import FastAPI, HTTPException
from strawberry.fastapi import GraphQLRouter

from mq_bridge import Caller

DB = "postgres://app:app@127.0.0.1:5432/app"
state = {}


@strawberry.type
class Customer:
    id: int
    name: str
    tier: str


@strawberry.type
class Order:
    id: int
    customer_id: int

    @strawberry.field
    async def customer(self) -> Optional[Customer]:
        row = await state["customers"].acall(id=self.customer_id)
        return Customer(**row) if row else None


@strawberry.type
class Query:
    @strawberry.field
    async def orders(self, first: int = 10) -> list[Order]:
        rows = await state["db"].fetch("SELECT id, customer_id FROM orders ORDER BY id LIMIT $1", first)
        return [Order(**dict(r)) for r in rows]


@asynccontextmanager
async def lifespan(app):
    state["db"] = await asyncpg.create_pool(DB)
    with Caller.from_file("routes.yaml", "customers") as customers:
        state["customers"] = customers
        yield
    await state["db"].close()


app = FastAPI(lifespan=lifespan)
app.include_router(GraphQLRouter(strawberry.Schema(Query)), prefix="/graphql")


@app.get("/customers/{customer_id}")
async def get_customer(customer_id: int):
    row = await state["customers"].acall(id=customer_id)
    if row is None:
        raise HTTPException(status_code=404)
    return row
