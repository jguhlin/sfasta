# About

SFASTA is a WORM-oriented container format for FASTA/Q style sequence data.

The core goals are:

- fast random-access lookups by sequence ID
- competitive compression with user-configurable profiles
- clean Rust API for both sync and async readers
- practical support for large modern datasets (genomes, proteins, long-read sets)

Unlike tarball-style formats, SFASTA stores:

- compressed stream blocks for sequence, IDs, headers, masking, and optional scores
- a compact in-file index for locating sequence metadata quickly
- an explicit directory table so readers can jump directly to each component

The design intentionally avoids mutable-in-place index updates.
Files are written once and treated as immutable containers optimized for read-heavy
workloads.
