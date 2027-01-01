// send FILE PORT PASSWORD BYTES: a file by Homebrew's SRT, which has OpenSSL, at a stream's pace.
#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <srt/srt.h>

int main(int count, char **words)
{
    char bytes[1316];
    struct sockaddr_in to = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    size_t size;
    int length, latency = 1000;
    FILE *from;
    SRTSOCKET srt;

    if (count != 5 || !(from = fopen(words[1], "rb")))
        return 2;
    to.sin_port = htons(atoi(words[2]));
    length = atoi(words[4]);
    srt_startup();
    srt = srt_create_socket();
    srt_setsockflag(srt, SRTO_PASSPHRASE, words[3], strlen(words[3]));
    srt_setsockflag(srt, SRTO_PBKEYLEN, &length, sizeof(length));
    srt_setsockflag(srt, SRTO_LATENCY, &latency, sizeof(latency));
    if (srt_connect(srt, (struct sockaddr *)&to, sizeof(to)) == SRT_ERROR)
        goto failed;
    while ((size = fread(bytes, 1, sizeof(bytes), from)) > 0) {
        if (srt_sendmsg2(srt, bytes, (int)size, NULL) == SRT_ERROR)
            goto failed;
        usleep(1000);
    }
    sleep(3);
    srt_close(srt);
    srt_cleanup();
    return 0;
failed:
    fprintf(stderr, "send: %s\n", srt_getlasterror_str());
    return 1;
}
