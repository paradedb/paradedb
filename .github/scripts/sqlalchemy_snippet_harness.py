"""Run each example with the tutorial model and a fresh SQLAlchemy session."""

# pylint: disable=import-error

import os
import runpy
import sys

from models import MockItem
from sqlalchemy import create_engine
from sqlalchemy.orm import Session

engine = create_engine(
    os.environ["DATABASE_URL"].replace("postgres://", "postgresql+psycopg://", 1)
)
with Session(engine) as session:
    runpy.run_path(
        sys.argv[1],
        init_globals={"MockItem": MockItem, "engine": engine, "session": session},
    )
