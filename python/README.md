# sfasta Python bindings

The module exposes a small API for loading `.sfasta` files and fetching sequences.

## Build (editable install)

```bash
maturin develop --manifest-path python/pyproject.toml
```

or:

```bash
python -m pip install -e python
```

## API

```python
import sfasta

f = sfasta.Sfasta("/path/to/genome.sfasta")
len(f)               # number of sequences
f.get_sequence("chr1")  # bytes
f.get_sequence_record("chr1")  # (id, header, sequence, scores)
f.get_sequence_record_by_index(0)  # (id, header, sequence, scores)
f.list_ids()         # list of string IDs
```

## Run binding smoke tests

```bash
cargo build -p sfasta-python
python3 -m unittest python/tests/test_sfasta_bindings.py
```
