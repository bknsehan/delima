CC ?= cc
PKG_CONFIG ?= pkg-config
OUT ?= delima-library-txd
CFLAGS ?= -O2
WARN = -Wall -Wextra -Wno-unused-parameter -Wno-deprecated-declarations
PKGS = libsystemd polkit-gobject-1

all: $(OUT)

$(OUT): main.c tx.c tx.h
	$(CC) $(CFLAGS) $(WARN) $(shell $(PKG_CONFIG) --cflags $(PKGS)) -o $@ main.c tx.c \
		$(shell $(PKG_CONFIG) --libs $(PKGS)) -lcrypto -lalpm

clean:
	rm -f $(OUT)

.PHONY: all clean
