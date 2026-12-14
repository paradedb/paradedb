"""Execute extracted Django docs snippets against the local snippet models."""

# pylint: disable=import-error,too-few-public-methods

from __future__ import annotations

import getpass
import os

import django
from django.conf import settings
from django.contrib.postgres.fields import ArrayField, IntegerRangeField
from django.db import models
from paradedb.queryset import ParadeDBManager
from paradedb.vector import VectorField

DATABASES = {
    "default": {
        "ENGINE": "django.db.backends.postgresql",
        "NAME": os.environ.get("PARADEDB_DATABASE", "postgres"),
        "USER": os.environ.get("PARADEDB_USER", getpass.getuser()),
        "PASSWORD": os.environ.get("PARADEDB_PASSWORD", ""),
        "HOST": os.environ.get("PARADEDB_HOST", "localhost"),
        "PORT": int(os.environ.get("PARADEDB_PORT", "28819")),
    }
}


def configure_django() -> None:
    """Initialize Django once for snippet execution."""
    if settings.configured:
        return

    settings.configure(
        DATABASES=DATABASES,
        INSTALLED_APPS=[
            "django.contrib.contenttypes",
            "django.contrib.postgres",
        ],
        DEFAULT_AUTO_FIELD="django.db.models.BigAutoField",
        SECRET_KEY="paradedb-docs-snippets",
    )
    django.setup()


configure_django()


class MockItem(models.Model):
    """Read-only model used by docs snippets that target `mock_items`."""

    id = models.IntegerField(primary_key=True)
    description = models.TextField()
    rating = models.IntegerField()
    category = models.CharField(max_length=255)
    in_stock = models.BooleanField()
    metadata = models.JSONField(null=True)
    created_at = models.DateTimeField(null=True)
    last_updated_date = models.DateField(null=True)
    latest_available_time = models.TimeField(null=True)
    weight_range = IntegerRangeField(null=True)
    embedding = VectorField(dimensions=8, null=True)

    objects = ParadeDBManager()

    class Meta:
        """Bind the model to the existing docs verification table."""

        app_label = "docs_snippets"
        managed = False
        db_table = "mock_items"


class Order(models.Model):
    """Read-only model used by docs snippets that target `orders`."""

    order_id = models.IntegerField(primary_key=True)
    product = models.ForeignKey(
        MockItem,
        db_column="product_id",
        on_delete=models.DO_NOTHING,
        related_name="orders",
        to_field="id",
    )
    order_quantity = models.IntegerField()
    order_total = models.DecimalField(max_digits=10, decimal_places=2)
    customer_name = models.CharField(max_length=255)

    objects = ParadeDBManager()

    class Meta:
        """Bind the model to the existing docs verification table."""

        app_label = "docs_snippets"
        managed = False
        db_table = "orders"


class ArrayDemo(models.Model):
    """Read-only model used by docs snippets that target `array_demo`."""

    id = models.IntegerField(primary_key=True)
    categories = ArrayField(models.TextField())

    class Meta:
        """Bind the model to the existing docs verification table."""

        app_label = "docs_snippets"
        managed = False
        db_table = "array_demo"


class ShopSynonym(models.Model):
    """Read-only model used by docs snippets that target `shop_synonyms`."""

    rule = models.TextField(primary_key=True)

    class Meta:
        """Bind the model to the synonym rules table of the docs."""

        app_label = "docs_snippets"
        managed = False
        db_table = "shop_synonyms"


class Synonym(models.Model):
    """Read-only model used by docs snippets that target `synonyms`."""

    set_name = models.TextField()
    rule = models.TextField(primary_key=True)

    class Meta:
        """Bind the model to the table that holds several synonym sets."""

        app_label = "docs_snippets"
        managed = False
        db_table = "synonyms"


class MockItemGeo(models.Model):
    """Read-only geometric-filter fixture; the filter references location in SQL."""

    id = models.BigIntegerField(primary_key=True)
    description = models.TextField()
    objects = ParadeDBManager()

    class Meta:
        """Bind the model to the page-local geometric fixture."""

        app_label = "docs_snippets"
        managed = False
        db_table = "mock_items_geo"


class MockItemPath(models.Model):
    """Read-only hierarchical-filter fixture; path is referenced as raw SQL."""

    id = models.IntegerField(primary_key=True)
    description = models.TextField()
    objects = ParadeDBManager()

    class Meta:
        """Bind the model to the page-local hierarchical fixture."""

        app_label = "docs_snippets"
        managed = False
        db_table = "mock_items_paths"


class DocumentChunk(models.Model):
    """Model for the chunked search fixture."""

    id = models.BigIntegerField(primary_key=True)
    document_id = models.BigIntegerField(null=True)
    embedding = VectorField(dimensions=3)

    class Meta:
        """Bind the model to the table created by the setup tab."""

        app_label = "docs_snippets"
        managed = False
        db_table = "document_chunks"
