# `ruff-extras affected`

`ruff-extras affected` lists the packages in a [uv workspace](https://docs.astral.sh/uv/concepts/projects/workspaces/)
affected by a change. A package is affected when a file inside it changed, or when it depends on
an affected workspace member, directly or transitively, through `dependencies`,
`optional-dependencies`, `dependency-groups` or `tool.uv.dev-dependencies`.

```bash
# Compare the working tree with the merge base of origin/main
ruff-extras affected --base origin/main

# Or pipe in any diff, or a list of changed paths
git diff origin/main...HEAD | ruff-extras affected
git diff --name-only HEAD~1 | ruff-extras affected --output-format json
```

The workspace is found by walking up from the current directory (or `--project`) to the first
`pyproject.toml` declaring `[tool.uv.workspace]`. Paths in the diff are resolved relative to the
git repository root. Each changed file belongs to the member with the deepest directory
containing it; files outside every member, such as a virtual root's `uv.lock`, are listed under
`unowned_files` in the JSON output.

Pass files or directories to only list the packages affected through them: the packages inside
a directory, and the package a file or directory belongs to. Nothing is printed when none of
them is affected, which makes this a check of whether something needs to be rebuilt or deployed:

```bash
# Only the affected packages under apps/
ruff-extras affected --base origin/main apps/

# Is apps/api affected?
[ -n "$(ruff-extras affected --base origin/main apps/api)" ] && echo "deploy api"
```

## Tracing imports

By default any change to a package affects everything depending on it. With `--trace imports`,
packages are instead affected only when their code reaches a changed symbol:

```bash
ruff-extras affected --trace imports --base origin/main
```

Each changed line is mapped to the top-level statement containing it, which marks the names that
statement binds (`def`, `class`, assignments, imports) as changed, e.g. `core.math:multiply`.
Changes to other module-level code mark the module body as changed, which affects everything
importing that module. The code under `if __name__ == "__main__":` is not run by importing
the module, and only affects code using everything in the module. Starting from every module of a package, the trace follows:

- `from module import name` to that symbol, including re-exports through `__init__.py`
- `import module` to the names of the module that are used, as in `module.name`, or to
  everything in the module when it is used in another way, like being passed to a function
- `from module import *` to everything in the module
- references from a top-level definition to other top-level names in the same module
- imports inside functions and classes, which belong to the definition containing them. A
  module imported there with `from package import module` is followed to the names of it
  that are used, like one imported at the top level.
- the module bodies of parent packages, which run on import

Modules are found under each member's `src/` directory, or the member directory itself, and
imports are resolved within the workspace only. A module can also be imported by its path from
the first parent directory without an `__init__.py`, so `tests/helpers.py` is found as `helpers`
when `tests/` is not a package. A file is treated as entirely changed when the
diff has no line information for it (lists of paths, deleted or renamed-away files), and a
change to a member's `pyproject.toml` changes all of its modules. The JSON output lists the
changed symbols under `changed_symbols`.

### Changed dependencies

A change to the `uv.lock` of the workspace is followed to the code importing the packages that
changed. Each changed line is mapped to the package it is in, such as `uv.lock:httpx`, and a
changed package also affects the packages depending on it, as the lock lists them: a new
version of `h11` affects `httpcore`, and so `httpx`. Code depends on a package when it imports
one of its modules, at the top of a module or inside a function.

The modules of a package are read from the files of the packages installed in the virtual
environment: `.venv` in the workspace root, or the active one. That tells that `PyYAML` is
imported as `yaml`. When a package is not installed there, its modules are guessed from its
name (`acme_toolkit` for `acme-toolkit`, `dateutil` for `python-dateutil`), and a package
nothing seems to import affects all code of the workspace members requiring it.

- A change to pytest, to a package registering a pytest plugin, or to a package one of those
  depends on affects every test, as they take part in running all of them.
- A change to the entry of a workspace member changes all of its modules, as a change to its
  `pyproject.toml` does.
- A change outside of the packages, or a lock without line information, is a change to all of
  them.

Packages that are used without being imported, such as a database driver named in a URL, are
not followed.

### Methods

The methods of a class are symbols of their own, like `core.shapes:Circle.area`, so a change
to one method does not affect everything using the class. Code does not reference a method by
a name that can be looked up: it accesses an attribute of some value. So a method is reached
by code that reaches both:

- the class of the method, or a class deriving from it, and
- an access of an attribute with the name of the method, on any value, anywhere in what the
  code depends on.

```python
class Cart:
    def add(self, price): ...     # reached by test_add
    def total(self): ...          # reached by nothing here

def test_add(cart):               # a fixture returning a Cart
    cart.add(10)
```

The class is not looked up from the value the attribute is accessed on, so a call of `add` on
anything reaches the `add` methods of all classes the code reaches. Attributes named by
strings count as accessed: `getattr(value, "add")`, `monkeypatch.setattr(value, "add", ...)`,
`patch.object(value, "add")`, `patch("package.module.Cart.add")` and `methodcaller("add")`.
When the name is not known, as in `getattr(value, name)`, every method of the classes `value`
may be an instance of is reached. Those are told from `self`, the annotation of a parameter,
the return annotation of the function `value` is assigned from, or the class it is created
from. Otherwise the methods of all classes the code reaches are. Reading fields, as in
`getattr(value, field.name) for field in dataclasses.fields(value)`, reaches no methods.

A method is part of its class instead, and affects everything using the class, when it may be
called without being named in the workspace:

- it has a name like `__init__` or `__eq__`
- it has a decorator other than `staticmethod`, `classmethod`, `property`, `cached_property`,
  `abstractmethod`, `override`, `overload`, `final`, `contextmanager`, `asynccontextmanager`,
  `cache`, `lru_cache`, the `setter` of a property, or a function of the workspace that only
  wraps the method: one that calls it, returns it or reads its attributes, like a decorator
  running the method in a transaction. Other decorators may register the method to be called
  later, like `@router.get("/")` or `@pytest.fixture`.
- its class has a metaclass other than `ABCMeta`, or a decorator other than `dataclass`,
  `final`, `runtime_checkable` or `total_ordering`
- a class outside of the workspace is a base of its class, or of a class deriving from its
  class: such a class may call the methods it expects, as `logging.Handler` calls `emit`.
  `object`, `ABC`, `Generic` and `Protocol` are not taken to.
- a test class derives from its class, as pytest calls the tests and fixtures it inherits
- the class uses it by its plain name, as in `run = start`

Removing a method changes its class. Classes defined inside functions or other classes are
part of the definition containing them.

Paths narrow the trace to the code inside them. A package is then only affected by what its
modules in the paths reach, and by changes to its files in them, so a path can single out part
of a package:

```bash
# Packages under apps/ whose code reaches a changed symbol
ruff-extras affected --trace imports --base origin/main apps/

# Is the code in this directory affected, wherever in the workspace the change is?
ruff-extras affected --trace imports --base origin/main packages/core/src/core/billing/
```

Imports that cannot be seen statically, such as `importlib.import_module`, entry points or data
files read at runtime, are not followed.
