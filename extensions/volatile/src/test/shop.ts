/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/

import { mkdir, writeFile } from 'fs/promises';
import * as path from 'path';

/** A small Python project in which `Checkout.pay` depends on code in other files. */
export const SHOP: Readonly<Record<string, string>> = {
	'shop/__init__.py': '',
	'shop/models.py': `from dataclasses import dataclass, field


@dataclass
class Order:
	id: int
	items: list[int] = field(default_factory=list)
	paid: bool = False
`,
	'shop/pricing.py': `TAX = 0.2


def subtotal(items: list[int]) -> int:
	"""Add up the item prices."""
	total = 0
	for item in items:
		total += item
	return total


def with_tax(amount: float) -> float:
	return amount * (1 + TAX)
`,
	'shop/service.py': `from shop.models import Order
from shop.pricing import subtotal, with_tax


class Checkout:
	def __init__(self, rows: dict):
		self.rows = rows

	def pay(self, order: Order) -> float:
		"""Charge an order and store it as paid."""
		if order.paid:
			raise ValueError('already paid')
		amount = with_tax(subtotal(order.items))
		order.paid = True
		self.rows[order.id] = order
		return amount

	def refund(self, order: Order) -> None:
		self.rows.pop(order.id, None)
`,
	'shop/__main__.py': `from shop.models import Order
from shop.service import Checkout


def main() -> None:
	print(Checkout({}).pay(Order(1, [10, 20])))
`,
	'tests/test_service.py': `from shop.models import Order
from shop.service import Checkout


def test_pay():
	assert Checkout({}).pay(Order(1, [10, 20])) == 36
`,
};

export async function writeFiles(root: string, files: Readonly<Record<string, string>>): Promise<void> {
	for (const [name, text] of Object.entries(files)) {
		const file = path.join(root, name);
		await mkdir(path.dirname(file), { recursive: true });
		await writeFile(file, text);
	}
}
