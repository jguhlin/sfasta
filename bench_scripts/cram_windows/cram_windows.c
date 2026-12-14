#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include <htslib/cram.h>
#include <htslib/hfile.h>
#include <htslib/sam.h>

/* The versioned XXH3 entry point is exported by Linux's libxxhash.so.0. */
extern uint64_t XXH3_64bits(const void *, size_t);

#define ORDINAL_MAGIC UINT64_C(0x3144524f4d415243)
#define NAME_MAGIC UINT64_C(0x3144494d4d415243)
#define NAME_ROW_BYTES 6
#define WORKER_COUNT 4

typedef struct {
    uint64_t magic, archive_size, records, entries;
} IndexHeader;

typedef struct {
    uint64_t first, offset;
} Container;

typedef struct {
    void *data;
    size_t length;
} Mapping;

typedef struct {
    const char *archive;
    Mapping ordinal, name;
    const IndexHeader *header;
    const Container *containers;
    const uint32_t *buckets;
    const unsigned char *names;
    size_t bucket_count;
} Reader;

typedef struct {
    const char *name;
    uint64_t ordinal;
    uint32_t start;
} Request;

typedef struct {
    unsigned char *sequence, *quality;
    size_t capacity;
    char name[256];
} FullRead;

typedef struct {
    uint64_t ordinal;
    size_t request;
} Candidate;

typedef struct {
    size_t begin, end, container;
} Job;

typedef struct {
    const Reader *reader;
    const Request *requests;
    const Candidate *candidates;
    const Job *jobs;
    size_t begin, end, width;
    unsigned char *output, *valid;
    FullRead *full;
} Worker;

static void require(int condition, const char *message)
{
    if (!condition) {
        fprintf(stderr, "cram_windows: %s\n", message);
        exit(EXIT_FAILURE);
    }
}

static void *allocate(size_t count, size_t bytes)
{
    require(bytes == 0 || count <= SIZE_MAX / bytes, "allocation overflow");
    void *data = calloc(count ? count : 1, bytes);
    require(data != NULL, "allocation failed");
    return data;
}

static uint64_t archive_size(const char *path)
{
    struct stat info;
    require(stat(path, &info) == 0 && S_ISREG(info.st_mode), "archive stat failed");
    return info.st_size;
}

static FILE *output_file(const char *path)
{
    FILE *file = fopen(path, "wb");
    require(file != NULL, "cannot create index");
    return file;
}

static void write_data(FILE *file, const void *data, size_t bytes)
{
    require(fwrite(data, 1, bytes, file) == bytes, "index write failed");
}

void cram_build_ordinals(const char *archive, const char *path)
{
    cram_fd *cram = cram_open(archive, "r");
    require(cram != NULL, "cannot open CRAM");
    hFILE *stream = cram_fd_get_fp(cram);
    FILE *file = output_file(path);
    IndexHeader header = {ORDINAL_MAGIC, archive_size(archive), 0, 0};
    write_data(file, &header, sizeof(header));
    for (;;) {
        off_t offset = htell(stream);
        cram_container *container = cram_read_container(cram);
        require(container != NULL, "missing CRAM EOF container");
        int32_t count = cram_container_get_num_records(container);
        int32_t length = cram_container_get_length(container);
        int32_t slices;
        cram_container_get_landmarks(container, &slices);
        cram_free_container(container);
        if (count == 0) {
            require(cram_container_is_empty(cram), "unexpected empty CRAM container");
            break;
        }
        require(count > 0 && offset >= 0 && length > 0 && slices == 1,
                "expected one slice per non-empty CRAM container");
        Container row = {header.records, (uint64_t)offset};
        write_data(file, &row, sizeof(row));
        header.records += (uint32_t)count;
        header.entries++;
        require(hseek(stream, length, SEEK_CUR) >= 0, "cannot skip CRAM container");
    }
    require(header.records && header.records <= UINT32_MAX, "invalid record count");
    require(fseek(file, 0, SEEK_SET) == 0, "index header seek failed");
    write_data(file, &header, sizeof(header));
    require(fclose(file) == 0 && cram_close(cram) == 0, "index close failed");
}

static Mapping map_file(const char *path)
{
    size_t length = archive_size(path);
    require(length >= sizeof(IndexHeader), "truncated sidecar");
    int fd = open(path, O_RDONLY);
    require(fd >= 0, "cannot open sidecar");
    void *data = mmap(NULL, length, PROT_READ, MAP_PRIVATE, fd, 0);
    close(fd);
    require(data != MAP_FAILED, "cannot map sidecar");
    return (Mapping){data, length};
}

void *cram_reader_open(const char *archive, const char *ordinal, const char *name)
{
    Reader *reader = allocate(1, sizeof(*reader));
    reader->archive = strdup(archive);
    require(reader->archive != NULL, "archive name allocation failed");
    reader->ordinal = map_file(ordinal);
    reader->header = reader->ordinal.data;
    const IndexHeader *header = reader->header;
    require(header->magic == ORDINAL_MAGIC && header->archive_size == archive_size(archive)
            && header->entries > 0 && header->records <= UINT32_MAX
            && (reader->ordinal.length - sizeof(*header)) / sizeof(Container) == header->entries,
            "invalid ordinal sidecar");
    reader->containers = (const Container *)(header + 1);
    if (name) {
        reader->name = map_file(name);
        const IndexHeader *nh = reader->name.data;
        require(nh->magic == NAME_MAGIC && nh->archive_size == header->archive_size
                && nh->records == header->records && nh->entries && nh->entries <= UINT32_MAX
                && (nh->entries & (nh->entries - 1)) == 0, "invalid name sidecar header");
        size_t directory_bytes = (nh->entries + 1) * sizeof(uint32_t);
        require(reader->name.length == sizeof(*nh) + directory_bytes + nh->records * NAME_ROW_BYTES,
                "invalid name sidecar length");
        reader->bucket_count = nh->entries;
        reader->buckets = (const uint32_t *)(nh + 1);
        reader->names = (const unsigned char *)reader->buckets + directory_bytes;
    }
    return reader;
}

void cram_reader_close(void *opaque)
{
    Reader *reader = opaque;
    munmap(reader->ordinal.data, reader->ordinal.length);
    if (reader->name.data) munmap(reader->name.data, reader->name.length);
    free((void *)reader->archive);
    free(reader);
}

void cram_build_names(const char *archive, const char *ordinal, const char *path)
{
    Reader *reader = cram_reader_open(archive, ordinal, NULL);
    uint32_t records = reader->header->records;
    size_t bucket_count = 1;
    while (bucket_count * 128 < records) bucket_count *= 2;
    uint64_t *hashes = allocate(records, sizeof(*hashes));
    uint32_t *buckets = allocate(bucket_count + 1, sizeof(*buckets));
    htsFile *file = sam_open(archive, "r");
    require(file != NULL, "cannot open CRAM for names");
    require(hts_set_opt(file, CRAM_OPT_REQUIRED_FIELDS, SAM_QNAME) == 0,
            "cannot select CRAM name lane");
    sam_hdr_t *header = sam_hdr_read(file);
    bam1_t *record = bam_init1();
    require(header && record, "CRAM name reader initialization failed");
    for (uint32_t i = 0; i < records; i++) {
        require(sam_read1(file, header, record) >= 0, "truncated CRAM name stream");
        const char *name = bam_get_qname(record);
        uint64_t hash = XXH3_64bits(name, strlen(name));
        hashes[i] = hash;
        buckets[(hash & (bucket_count - 1)) + 1]++;
    }
    require(sam_read1(file, header, record) == -1, "CRAM count differs from ordinal index");
    for (size_t bucket = 0; bucket < bucket_count; bucket++) buckets[bucket + 1] += buckets[bucket];
    uint32_t *cursor = allocate(bucket_count, sizeof(*cursor));
    memcpy(cursor, buckets, bucket_count * sizeof(*cursor));
    unsigned char *entries = allocate(records, NAME_ROW_BYTES);
    for (uint32_t i = 0; i < records; i++) {
        uint16_t fingerprint = hashes[i] >> 48;
        size_t bucket = hashes[i] & (bucket_count - 1);
        unsigned char *entry = entries + (size_t)cursor[bucket]++ * NAME_ROW_BYTES;
        memcpy(entry, &fingerprint, sizeof(fingerprint));
        memcpy(entry + sizeof(fingerprint), &i, sizeof(i));
    }
    IndexHeader result = {NAME_MAGIC, reader->header->archive_size, records, bucket_count};
    FILE *out = output_file(path);
    write_data(out, &result, sizeof(result));
    write_data(out, buckets, (bucket_count + 1) * sizeof(*buckets));
    write_data(out, entries, (size_t)records * NAME_ROW_BYTES);
    require(fclose(out) == 0, "cannot close name index");
    bam_destroy1(record);
    sam_hdr_destroy(header);
    require(sam_close(file) == 0, "cannot close name stream");
    free(entries);
    free(cursor);
    free(buckets);
    free(hashes);
    cram_reader_close(reader);
}

static size_t find_container(const Reader *reader, uint64_t ordinal)
{
    size_t low = 0, high = reader->header->entries;
    while (low + 1 < high) {
        size_t middle = low + (high - low) / 2;
        if (reader->containers[middle].first <= ordinal) low = middle;
        else high = middle;
    }
    return low;
}

static int compare_ordinals(const void *a, const void *b)
{
    uint64_t left = ((const Candidate *)a)->ordinal, right = ((const Candidate *)b)->ordinal;
    return (left > right) - (left < right);
}

static void copy_full_read(const bam1_t *record, FullRead *target)
{
    size_t length = record->core.l_qseq;
    const char *name = bam_get_qname(record);
    size_t name_length = strlen(name);
    require(length == target->capacity && name_length < sizeof(target->name),
            "unexpected FASTQ read length or name length");
    memcpy(target->name, name, name_length + 1);
    const uint8_t *sequence = bam_get_seq(record);
    const uint8_t *quality = bam_get_qual(record);
    for (size_t j = 0; j < length; j++) {
        target->sequence[j] = seq_nt16_str[bam_seqi(sequence, j)];
        require(quality[j] <= 93, "missing or invalid FASTQ quality");
        target->quality[j] = quality[j] + 33;
    }
}

static int required_fields(const Worker *work)
{
    if (work->full) return SAM_SEQ | SAM_QNAME | SAM_QUAL;
    return SAM_SEQ | (work->reader->names ? SAM_QNAME : 0);
}

static size_t end_of_container_run(const Worker *work, size_t first)
{
    size_t end = first + 1;
    while (end < work->end &&
           work->jobs[end].container == work->jobs[end - 1].container + 1)
        end++;
    return end;
}

static void copy_request(const Worker *work, const bam1_t *record, size_t slot)
{
    const Request *request = &work->requests[slot];
    if (request->name && strcmp(request->name, bam_get_qname(record))) return;

    if (work->full) {
        copy_full_read(record, &work->full[slot]);
    } else {
        size_t length = record->core.l_qseq;
        if (request->start > length || work->width > length - request->start)
            return;
        const uint8_t *sequence = bam_get_seq(record);
        unsigned char *target = work->output + slot * work->width;
        for (size_t j = 0; j < work->width; j++)
            target[j] = seq_nt16_str[bam_seqi(sequence, request->start + j)];
    }
    work->valid[slot] = 1;
}

static void read_container_run(const Worker *work, bam1_t *record, int fields,
                               size_t first, size_t last)
{
    htsFile *file = sam_open(work->reader->archive, "r");
    require(file && hts_set_opt(file, CRAM_OPT_REQUIRED_FIELDS, fields) == 0,
            "cannot select CRAM data series");
    sam_hdr_t *header = sam_hdr_read(file);
    Container start = work->reader->containers[work->jobs[first].container];
    require(header && cram_seek(file->fp.cram, start.offset, SEEK_SET) == 0,
            "CRAM seek failed");

    size_t candidate = work->jobs[first].begin;
    size_t end = work->jobs[last].end;
    for (uint64_t ordinal = start.first; candidate < end; ordinal++) {
        require(sam_read1(file, header, record) >= 0, "CRAM seek reached an invalid record");
        while (candidate < end && work->candidates[candidate].ordinal == ordinal)
            copy_request(work, record, work->candidates[candidate++].request);
    }
    sam_hdr_destroy(header);
    require(sam_close(file) == 0, "cannot close CRAM read stream");
}

static void *query_worker(void *pointer)
{
    const Worker *work = pointer;
    int fields = required_fields(work);
    bam1_t *record = bam_init1();
    require(record != NULL, "record allocation failed");
    for (size_t first = work->begin; first < work->end;) {
        size_t end = end_of_container_run(work, first);
        read_container_run(work, record, fields, first, end - 1);
        first = end;
    }
    bam_destroy1(record);
    return NULL;
}

typedef struct {
    Candidate *items;
    size_t count, capacity;
} CandidateList;

static void add_candidate(CandidateList *candidates, uint64_t ordinal, size_t slot)
{
    if (candidates->count == candidates->capacity) {
        require(candidates->capacity <= SIZE_MAX / sizeof(Candidate) / 2,
                "candidate growth overflow");
        candidates->capacity *= 2;
        Candidate *items = realloc(candidates->items, candidates->capacity * sizeof(*items));
        require(items != NULL, "candidate growth failed");
        candidates->items = items;
    }
    candidates->items[candidates->count++] = (Candidate){ordinal, slot};
}

static void collect_name_candidates(const Reader *reader, const char *name,
                                    size_t slot, CandidateList *candidates)
{
    require(reader->names != NULL, "read-name lookup requested without an index");
    uint64_t hash = XXH3_64bits(name, strlen(name));
    size_t bucket = hash & (reader->bucket_count - 1);
    require(reader->buckets[bucket] <= reader->buckets[bucket + 1]
            && reader->buckets[bucket + 1] <= reader->header->records,
            "invalid name bucket");
    for (size_t row = reader->buckets[bucket]; row < reader->buckets[bucket + 1]; row++) {
        const unsigned char *entry = reader->names + row * NAME_ROW_BYTES;
        uint16_t fingerprint;
        memcpy(&fingerprint, entry, sizeof(fingerprint));
        if (fingerprint != hash >> 48) continue;
        uint32_t ordinal;
        memcpy(&ordinal, entry + sizeof(fingerprint), sizeof(ordinal));
        require(ordinal < reader->header->records, "invalid indexed ordinal");
        add_candidate(candidates, ordinal, slot);
    }
}

static CandidateList collect_candidates(const Reader *reader, const Request *requests,
                                        size_t count)
{
    CandidateList candidates = {allocate(count, sizeof(Candidate)), 0, count};
    for (size_t slot = 0; slot < count; slot++) {
        const Request *request = &requests[slot];
        if (request->name) {
            collect_name_candidates(reader, request->name, slot, &candidates);
        } else if (request->ordinal < reader->header->records) {
            add_candidate(&candidates, request->ordinal, slot);
        }
    }
    return candidates;
}

static size_t group_by_container(const Reader *reader, const CandidateList *candidates,
                                 Job *jobs)
{
    size_t count = 0;
    for (size_t begin = 0; begin < candidates->count;) {
        size_t container = find_container(reader, candidates->items[begin].ordinal);
        uint64_t limit = container + 1 == reader->header->entries
            ? reader->header->records : reader->containers[container + 1].first;
        size_t end = begin + 1;
        while (end < candidates->count && candidates->items[end].ordinal < limit)
            end++;
        jobs[count++] = (Job){begin, end, container};
        begin = end;
    }
    return count;
}

static void run_workers(Worker spec, size_t job_count)
{
    size_t max_workers = spec.full ? 1 : WORKER_COUNT;
    size_t workers = job_count < max_workers ? job_count : max_workers;
    Worker work[WORKER_COUNT];
    pthread_t pool[WORKER_COUNT];
    for (size_t i = 0; i < workers; i++) {
        work[i] = spec;
        work[i].begin = job_count * i / workers;
        work[i].end = job_count * (i + 1) / workers;
        if (i) require(pthread_create(&pool[i], NULL, query_worker, &work[i]) == 0,
                       "cannot start CRAM worker");
    }
    query_worker(&work[0]);
    for (size_t i = 1; i < workers; i++)
        require(pthread_join(pool[i], NULL) == 0, "cannot join CRAM worker");
}

static void query(void *opaque, const Request *requests, size_t count, size_t width,
                  unsigned char *output, unsigned char *valid, FullRead *full)
{
    Reader *reader = opaque;
    CandidateList candidates = collect_candidates(reader, requests, count);
    if (candidates.count) {
        qsort(candidates.items, candidates.count, sizeof(Candidate), compare_ordinals);
        Job *jobs = allocate(candidates.count, sizeof(*jobs));
        size_t job_count = group_by_container(reader, &candidates, jobs);
        run_workers((Worker){
            .reader = reader, .requests = requests, .candidates = candidates.items,
            .jobs = jobs, .width = width, .output = output, .valid = valid, .full = full,
        }, job_count);
        free(jobs);
    }
    free(candidates.items);
}

void cram_query(void *opaque, const Request *requests, size_t count, size_t width,
                unsigned char *output, unsigned char *valid)
{
    query(opaque, requests, count, width, output, valid, NULL);
}

void cram_query_full(void *opaque, const Request *requests, size_t count,
                     FullRead *records, unsigned char *valid)
{
    query(opaque, requests, count, 0, NULL, valid, records);
}
