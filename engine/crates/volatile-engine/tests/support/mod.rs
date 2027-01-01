/*---------------------------------------------------------------------------------------------
 *  Copyright (c) Microsoft Corporation. All rights reserved.
 *  Licensed under the MIT License. See License.txt in the project root for license information.
 *--------------------------------------------------------------------------------------------*/
//! A repository on disk for one test.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use volatile_engine::error::Cancellation;
use volatile_engine::workspace::{IndexLimits, Workspace};

static NEXT: AtomicUsize = AtomicUsize::new(0);

pub struct Repository {
    pub root: PathBuf,
}

impl Repository {
    pub fn new(files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "volatile-engine-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let repository = Self { root };
        fs::create_dir_all(&repository.root).unwrap();
        for (path, text) in files {
            repository.write(path, text);
        }
        repository
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[allow(dead_code)]
    pub fn open(&self) -> Workspace {
        Workspace::open(&self.root, IndexLimits::default(), &Cancellation::default()).unwrap()
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A small service whose shape matches common Python repositories.
#[allow(dead_code)]
pub const SHOP: &[(&str, &str)] = &[
    (
        "shop/__init__.py",
        "from shop.models import Order\n\nprint('loading')\n",
    ),
    (
        "shop/models.py",
        "from dataclasses import dataclass, field\nfrom enum import Enum\n\n\nclass Status(Enum):\n    OPEN = 'open'\n    PAID = 'paid'\n\n\n@dataclass\nclass Order:\n    id: int\n    items: list[int] = field(default_factory=list)\n    status: Status = Status.OPEN\n\n    def is_paid(self) -> bool:\n        return self.status is Status.PAID\n\n    def describe(self) -> str:\n        return f'order {self.id}'\n",
    ),
    (
        "shop/pricing.py",
        "import logging\nimport os, re\n\nTAX = 0.2\nUNUSED = os.name\nlogger = logging.getLogger(__name__)\n\n\ndef subtotal(items: list[int]) -> int:\n    \"\"\"Add up the item prices.\"\"\"\n    total = 0\n    for item in items:\n        total += item\n    return total\n\n\ndef with_tax(amount: float) -> float:\n    logger.debug('tax')\n    return amount * (1 + TAX)\n\n\ndef unrelated():\n    return re.compile('x')\n",
    ),
    (
        "shop/repository.py",
        "from .models import Order\n\n\nclass Repository:\n    def __init__(self):\n        self.rows = {}\n\n    def save(self, order: Order) -> Order:\n        self.rows[order.id] = order\n        return order\n\n    def delete(self, order_id: int) -> None:\n        self.rows.pop(order_id, None)\n",
    ),
    (
        "shop/service.py",
        "from shop.models import Order, Status\nfrom shop.pricing import subtotal, with_tax\nfrom shop.repository import Repository\n\n\nclass Checkout:\n    \"\"\"Turns open orders into paid ones.\"\"\"\n\n    def __init__(self, repository: Repository):\n        self.repository = repository\n\n    def pay(self, order: Order) -> float:\n        \"\"\"Charge an order and store it as paid.\"\"\"\n        if order.is_paid():\n            raise ValueError('already paid')\n        amount = with_tax(subtotal(order.items))\n        order.status = Status.PAID\n        self.repository.save(order)\n        return amount\n\n    def refund(self, order: Order) -> None:\n        self.repository.delete(order.id)\n",
    ),
    (
        "tests/conftest.py",
        "import pytest\n\nfrom shop.repository import Repository\n\n\n@pytest.fixture\ndef repository():\n    return Repository()\n\n\n@pytest.fixture\ndef unused():\n    return None\n",
    ),
    (
        "tests/test_service.py",
        "from shop.models import Order\nfrom shop.service import Checkout\n\n\ndef make_order():\n    return Order(1, [10, 20])\n\n\ndef test_pay(repository):\n    assert Checkout(repository).pay(make_order()) == 36\n\n\ndef test_refund(repository):\n    Checkout(repository).refund(make_order())\n",
    ),
];
