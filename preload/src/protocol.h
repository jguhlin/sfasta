#ifndef SFASTA_PROTOCOL_H
#define SFASTA_PROTOCOL_H

#include <stdint.h>

#define SFASTA_PROTOCOL_VERSION 1
#define SFASTA_HELLO 1
#define SFASTA_REGISTER 2
#define SFASTA_FASTA 1
#define SFASTA_FASTQ 2
#define SFASTA_BQ 3
#define SFASTA_VBQ 4
#define SFASTA_CBQ 5

/* Local socket protocol. Registration carries one open source FD via SCM_RIGHTS. */
struct sfasta_request {
    uint8_t version, operation, format, reserved;
};
struct sfasta_reply {
    int32_t error;
    uint32_t reserved;
    uint64_t inode;
};

_Static_assert(sizeof(struct sfasta_request) == 4, "request size");
_Static_assert(sizeof(struct sfasta_reply) == 16, "reply size");

#endif
