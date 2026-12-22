"""Evaluate documented queries as an interactive Django shell would."""

# pylint: disable=import-error

import ast
import getpass
import os
import sys
from pathlib import Path

import django
from django.apps import apps
from django.conf import settings
from django.db.models import QuerySet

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


settings.configure(INSTALLED_APPS=["myapp"], DATABASES=DATABASES)
django.setup()


def evaluate(result):
    """Force lazy queries to reach PostgreSQL."""
    if isinstance(result, QuerySet):
        list(result)


path = Path(sys.argv[1])
tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
sys.displayhook = evaluate
exec(  # noqa: S102  # pylint: disable=exec-used
    compile(ast.Interactive(tree.body), str(path), "single"),
    {"MockItem": apps.get_model("myapp", "MockItem"), "__name__": "__main__"},
)
