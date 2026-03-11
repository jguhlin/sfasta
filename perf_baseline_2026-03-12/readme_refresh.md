# README Refresh Benchmarks

Datasets:

- `uniprot_sprot.fasta` from `/mnt/data/data/sfasta_testing/uniprot_sprot.fasta`
- `Vgerm.assembly.fna` from `/mnt/data/data/sfasta_testing/Vgerm.assembly.fna`

Environment:

- binary: `./target/release/sfa`
- threads: `16` for conversion
- benchmark date: `2026-03-12`

## Conversion Times

### UniProt default

```
real 2.30
user 12.09
sys 2.40
maxrss 520516

```

### UniProt archive

```
real 56.62
user 339.75
sys 72.89
maxrss 3644656

```

### Vgerm archive-dna

```
real 3.87
user 21.43
sys 7.15
maxrss 1778396

```

## Size Summary

```csv
name,bytes
uniprot_raw_fasta,284812502
uniprot_sfasta_default,81704845
uniprot_sfasta_archive,69663360
uniprot_bgzip,95854091
uniprot_bgzip_fai,23216814
uniprot_zstd,78660457
vgerm_archive_dna_sfasta,42310527
```

## Random Access

UniProt, 200 IDs, 5 hyperfine runs:

| Command | Mean [ms] | Min [ms] | Max [ms] | Relative |
|:---|---:|---:|---:|---:|
| `./target/release/sfa faidx /tmp/readme_refresh/uniprot_sprot.sfasta --ids-file /tmp/readme_refresh/uniprot_ids_200.txt >/dev/null` | 355.2 ± 5.2 | 350.8 | 361.9 | 1.00 |
| `samtools faidx /tmp/readme_refresh/uniprot_sprot.fasta.gz $(tr "\n" " " </tmp/readme_refresh/uniprot_ids_200.txt) >/dev/null` | 446.5 ± 2.3 | 444.5 | 450.4 | 1.26 ± 0.02 |

## Store Breakdown

### UniProt default

```
file: /tmp/readme_refresh/uniprot_default.sfasta
version: 1
compression profile: default
size: 77.92 MiB (81704845)

        header       272 B           272    0.00%
Accounted bytes
      sequence   55.69 MiB      58392287   71.47%  blocks=397 block_size=524288 compression=ZSTD
        header        13 B            13    0.00%
       payload   55.68 MiB      58389037   99.99%
     blk_index    3.16 KiB          3237    0.01%
       headers    6.54 MiB       6858515    8.39%  blocks=119 block_size=524288 compression=ZSTD
        header        13 B            13    0.00%
       payload    6.54 MiB       6857489   99.99%
     blk_index      1013 B          1013    0.01%
           ids    4.65 MiB       4871593    5.96%  entries=571282 pages=2232 page_target=256 restart=16
       seqlocs    5.03 MiB       5270192    6.45%  entries=571282 pages=2232 page_target=256 restart=16 compression=ZSTD fixed_layouts=152 covered=6491
    len_prefix         8 B             8    0.00%
     comp_meta         6 B             6    0.00%
     fixed_tbl    4.16 KiB          4264    0.08%
       payload    4.98 MiB       5221254   99.07%
         index   43.61 KiB         44660    0.85%
     fixed_ref   50.71 KiB         51928    0.99%  stored in payload
  avoided_locs  108.64 KiB        111252    2.11%  explicit seq/score loc bytes avoided
      id_index    6.02 MiB       6311978    7.73%  entries=571282 pages=2242
         pages    5.93 MiB       6213254   98.44%
      metadata   96.41 KiB         98724    1.56%
     accounted   77.92 MiB      81704837  100.00%
      residual         8 B             8    0.00%

```

### UniProt archive

```
file: /tmp/readme_refresh/uniprot_archive.sfasta
version: 1
compression profile: archive
size: 66.44 MiB (69663360)

        header       272 B           272    0.00%
Accounted bytes
      sequence   50.07 MiB      52498535   75.36%  blocks=9 block_size=33554432 compression=ZSTD
        header        13 B            13    0.00%
       payload   50.07 MiB      52498389  100.00%
     blk_index       133 B           133    0.00%
       headers    3.64 MiB       3814090    5.48%  blocks=4 block_size=33554432 compression=XZ
        header        13 B            13    0.00%
       payload    3.64 MiB       3813984  100.00%
     blk_index        93 B            93    0.00%
           ids    3.84 MiB       4027370    5.78%  entries=571282 pages=558 page_target=1024 restart=64
       seqlocs    4.30 MiB       4511817    6.48%  entries=571282 pages=558 page_target=1024 restart=64 compression=ZSTD fixed_layouts=152 covered=6491
    len_prefix         8 B             8    0.00%
     comp_meta         6 B             6    0.00%
     fixed_tbl    4.16 KiB          4264    0.09%
       payload    4.29 MiB       4496359   99.66%
         index   10.92 KiB         11180    0.25%
     fixed_ref   50.71 KiB         51928    1.15%  stored in payload
  avoided_locs   76.56 KiB         78396    1.74%  explicit seq/score loc bytes avoided
      id_index    4.59 MiB       4811268    6.91%  entries=571282 pages=141
         pages    4.58 MiB       4804988   99.87%
      metadata    6.13 KiB          6280    0.13%
     accounted   66.44 MiB      69663352  100.00%
      residual         8 B             8    0.00%

```

### Vgerm archive-dna

```
file: /tmp/readme_refresh/Vgerm.assembly.sfasta
version: 1
compression profile: archive-dna
size: 40.35 MiB (42310527)

        header       272 B           272    0.00%
Accounted bytes
      sequence   39.30 MiB      41209185   97.40%  blocks=8 block_size=33554432 compression=ZSTD
        header        13 B            13    0.00%
       payload   39.30 MiB      41209047  100.00%
     blk_index       125 B           125    0.00%
       headers       242 B           242    0.00%  blocks=3 block_size=33554432 compression=ZSTD
        header        13 B            13    5.37%
       payload       144 B           144   59.50%
     blk_index        85 B            85   35.12%
       masking    1.05 MiB       1098644    2.60%  blocks=3 block_size=33554432 compression=ZSTD
        header        13 B            13    0.00%
       payload    1.05 MiB       1098546   99.99%
     blk_index        85 B            85    0.01%
           ids       256 B           256    0.00%  entries=138 pages=1 page_target=1024 restart=64
       seqlocs    1.32 KiB          1351    0.00%  entries=138 pages=1 page_target=1024 restart=64 compression=ZSTD fixed_layouts=0 covered=0
    len_prefix         8 B             8    0.59%
     comp_meta         6 B             6    0.44%
     fixed_tbl         8 B             8    0.59%
       payload    1.26 KiB          1289   95.41%
         index        40 B            40    2.96%
      id_index       569 B           569    0.00%  entries=138 pages=1
         pages       449 B           449   78.91%
      metadata       120 B           120   21.09%
     accounted   40.35 MiB      42310519  100.00%
      residual         8 B             8    0.00%

```
