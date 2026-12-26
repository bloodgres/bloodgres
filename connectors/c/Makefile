BLOODGRES_LIB_DIR ?= ../../blood/target
BLOODGRES_INC_DIR ?= $(BLOODGRES_LIB_DIR)/include
BLOODGRES_STATIC_LIB ?= $(BLOODGRES_LIB_DIR)/libbloodgres.a

CC ?= cc
CFLAGS ?= -std=c11 -O2 -Wall -Wextra -Werror
CPPFLAGS += -I. -I$(BLOODGRES_INC_DIR)

UNAME_S := $(shell uname -s)
ifeq ($(UNAME_S),Darwin)
  LDLIBS ?= -lpthread -lm
else
  LDLIBS ?= -lpthread -ldl -lm
endif

.PHONY: all run test clean

all: example

example: example.c bloodgres_client.h $(BLOODGRES_STATIC_LIB)
	$(CC) $(CFLAGS) $(CPPFLAGS) -o $@ example.c $(BLOODGRES_STATIC_LIB) $(LDFLAGS) $(LDLIBS)

run test: example
	./example

clean:
	rm -f example
