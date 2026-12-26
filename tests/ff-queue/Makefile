CFLAGS = -O2 -Wall -Wextra -Werror -I../../mainline

all: test_ff_queue

test_ff_queue: test_ff_queue.c ../../mainline/hidpp_dd_ff_queue.h
	$(CC) $(CFLAGS) -o $@ $<

run: test_ff_queue
	./test_ff_queue

clean:
	rm -f test_ff_queue

.PHONY: all run clean
