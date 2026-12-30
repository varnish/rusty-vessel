# Rusty Vessel build & install Makefile.
#
# This is a thin wrapper around `cargo` plus the install/uninstall logic
# distro packagers expect.
#
# Install-time dependency: `patchelf` (for embedding SONAME into the
# installed shared library).

# --- Project metadata ---------------------------------------------------------
#
# VERSION is read from the workspace Cargo.toml (single source of truth)
# and is the release version: the crate, pkg-config and BUILDINFO all
# carry it.
#
# SOMAJOR is the C library's ABI major, independent of VERSION and
# maintained by hand: bump it on any change to an exported C symbol's
# signature or a repr(C) layout, whatever the crate version does. It
# is the SONAME (librusty_vessel_api.so.N). The crate version says
# nothing about the ABI; a Rust-side change may be benign there and
# break it here.
#
# SOFULL is the real file's suffix, SOMAJOR followed by VERSION. Nothing
# reads it beyond ldconfig's ordering within one major, so it is derived
# and names the release that built the file.

VERSION    := $(shell sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
SOMAJOR    := 3
SOFULL     := $(SOMAJOR).$(VERSION)
GIT        ?= git

# Git-derived build identity, which BUILDINFO records. A source tarball
# has no .git and is reported as unknown; a .git that git cannot read is
# an error, since a build without its commit could not be traced back. A
# build driven from outside the tree, like CI's FreeBSD VM, is handed
# the identity the host derived, so the build environment itself needs
# no git.
ifdef GIT_COMMIT
ifndef GIT_DESCRIBE
$(error GIT_COMMIT was given without GIT_DESCRIBE)
endif
else ifneq ($(wildcard .git),)
GIT_COMMIT   := $(shell $(GIT) rev-parse --verify HEAD 2>/dev/null)
ifeq ($(GIT_COMMIT),)
$(error git cannot read this repository; run `git status` to see why)
endif
GIT_DESCRIBE := $(shell $(GIT) describe --always --tags --dirty)
else
GIT_COMMIT   := unknown
GIT_DESCRIBE := unknown
endif

ifeq ($(VERSION),)
$(error Could not parse version from workspace Cargo.toml)
endif

# --- GNU-style install paths --------------------------------------------------

PREFIX     ?= /usr/local
EXEC_PREFIX?= $(PREFIX)
BINDIR     ?= $(EXEC_PREFIX)/bin
LIBDIR     ?= $(EXEC_PREFIX)/lib
# Build-time helpers (rusty-vessel-codegen) are not user commands, so they
# go in libexecdir, not bindir. Distributions differ on the place: Debian
# uses /usr/lib, Fedora /usr/libexec.
LIBEXECDIR ?= $(EXEC_PREFIX)/libexec
INCLUDEDIR ?= $(PREFIX)/include
DATADIR    ?= $(PREFIX)/share
DOCDIR     ?= $(PREFIX)/share/doc
PCDIR      ?= $(LIBDIR)/pkgconfig
DESTDIR    ?=

# --- Tools --------------------------------------------------------------------

CARGO      ?= cargo
INSTALL    ?= install
PATCHELF   ?= patchelf

# --- Build configuration ------------------------------------------------------

PROFILE    ?= release
ifeq ($(PROFILE),release)
PROFILE_FLAG := --release
else
PROFILE_FLAG :=
endif

# Root of everything the build writes. Overriding it keeps builds for
# different environments apart, e.g. a container's next to the host's own.
TARGET_DIR ?= $(or $(CARGO_TARGET_DIR),target)
export CARGO_TARGET_DIR := $(TARGET_DIR)

BUILD_DIR  := $(TARGET_DIR)/$(PROFILE)
HEADER_SRC := api/target/include/rusty-vessel/rusty-vessel.h
NET_HEADER_SRC := api/target/include/rusty-vessel/rusty-vessel-net.h
HEADER_SUBDIR := rusty-vessel

# The rusty-vessel crate as `cargo package` writes it.
CRATE      := rusty-vessel-$(VERSION)
CRATE_FILE := $(TARGET_DIR)/package/$(CRATE).crate

# Shared library naming follows the SONAME convention:
#   librusty_vessel_api.so.$(SOFULL)    real file (versioned)
#   librusty_vessel_api.so.$(SOMAJOR)   SONAME symlink (runtime linker)
#   librusty_vessel_api.so              dev symlink (compile-time linker)
LIB        := librusty_vessel_api.so
LIB_SONAME := $(LIB).$(SOMAJOR)
LIB_REAL   := $(LIB).$(SOFULL)
PC         := rusty-vessel.pc
PC_UNINSTALLED := rusty-vessel-uninstalled.pc
BUILDINFO  := BUILDINFO

# SPDX expression the workspace and every Rust source file declare;
# `license-check` holds them to it.
PKG_LICENSE := MIT OR Apache-2.0

# --- Phony targets ------------------------------------------------------------

.PHONY: all build build-bins build-lib build-demos build-crate buildinfo pc-uninstalled \
        install install-lib install-dev install-tools install-pc install-crate \
        uninstall test test-rs test-c fmt clippy license-check ci check clean

all: build

# --- Build --------------------------------------------------------------------

build: build-bins build-lib pc-uninstalled

build-bins:
	$(CARGO) build $(PROFILE_FLAG) -p rusty-vessel-codegen

build-lib:
	$(CARGO) build $(PROFILE_FLAG) -p rusty-vessel-api

build-demos:
	$(CARGO) build $(PROFILE_FLAG) -p demo-client -p demo-server

# `cargo package` also builds the packaged source on its own, outside
# the workspace. The tree may be dirty, which the crate's
# .cargo_vcs_info.json records.
build-crate:
	$(CARGO) package -p rusty-vessel --allow-dirty

# BUILDINFO lets an installed system be traced back to the commit and
# toolchain that produced it.
buildinfo:
	@mkdir -p $(BUILD_DIR)
	@printf '%s\n' \
	    "version: $(VERSION)" \
	    "somajor: $(SOMAJOR)" \
	    "commit: $(GIT_COMMIT)" \
	    "describe: $(GIT_DESCRIBE)" \
	    "date: $$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
	    "rustc: $$(rustc --version)" \
	    "target: $$(rustc -vV | sed -n 's/^host: //p')" \
	    > $(BUILD_DIR)/$(BUILDINFO)

# The uninstalled pkg-config file describes the build in BUILD_DIR,
# letting a C project build against it without installing. pkg-config
# prefers it to an installed rusty-vessel.pc:
#
#   PKG_CONFIG_PATH=$(abspath $(BUILD_DIR)) pkg-config --cflags --libs rusty-vessel
#
# Unlike the installed file it bakes in an rpath: the build-tree .so has
# no SONAME and lives outside the linker's default search path. Its
# crate is the rusty-vessel crate's source in the tree.
pc-uninstalled:
	@mkdir -p $(BUILD_DIR)
	@printf '%s\n' \
	    'libdir=$(abspath $(BUILD_DIR))' \
	    'includedir=$(abspath api/target/include)' \
	    'codegen=$${libdir}/rusty-vessel-codegen' \
	    'crate=$(abspath rusty-vessel)' \
	    'somajor=$(SOMAJOR)' \
	    '' \
	    'Name: rusty-vessel' \
	    'Description: Rusty Vessel C API (build tree, $(PROFILE))' \
	    'Version: $(VERSION)' \
	    'Libs: -L$${libdir} -lrusty_vessel_api -Wl,-rpath,$${libdir}' \
	    'Cflags: -I$${includedir}' \
	    > $(BUILD_DIR)/$(PC_UNINSTALLED)

test: test-rs test-c

test-rs:
	$(CARGO) test --workspace

test-c:
	$(CARGO) xtask test-c

check:
	$(CARGO) check --workspace

fmt:
	$(CARGO) fmt --all --check

clippy:
	$(CARGO) clippy --workspace --all-targets -- -D warnings

# A crate that could reach crates.io carries both license texts: every
# workspace member either sets `publish = false` or packages LICENSE-MIT
# and LICENSE-APACHE, identical to the ones at the top of the tree. The
# packaged list is checked as well as the files, since a manifest's
# `include` leaves them out without a word.
#
# Every Rust source file starts with the copyright line and the SPDX
# identifier, in that order.
license-check:
	@fail=; \
	grep -qx 'license = "$(PKG_LICENSE)"' Cargo.toml \
	    || { echo "Cargo.toml: the workspace license is not $(PKG_LICENSE)"; fail=1; }; \
	for m in $$(find . -name target -prune -o -name Cargo.toml -print); do \
	    d=$$(dirname $$m); \
	    [ $$d != . ] || continue; \
	    ! grep -qx 'publish = false' $$m || continue; \
	    list=$$($(CARGO) package --list --manifest-path $$m --allow-dirty 2>&1) \
	        || { echo "$$list"; fail=1; }; \
	    for l in LICENSE-MIT LICENSE-APACHE; do \
	        cmp -s $$d/$$l $$l \
	            || { echo "$$d/$$l: missing, or not the top-level $$l"; fail=1; }; \
	        echo "$$list" | grep -qx $$l \
	            || { echo "$$m: $$l is not in the packaged crate"; fail=1; }; \
	    done; \
	done; \
	for f in $$(find . -name target -prune -o -name '*.rs' -print); do \
	    sed -n 1p $$f | grep -Eqx '// Copyright \(c\) [0-9]{4} Varnish Software AS' \
	        && sed -n 2p $$f | grep -qx '// SPDX-License-Identifier: $(PKG_LICENSE)' \
	        || { echo "$$f: no license header"; fail=1; }; \
	done; \
	[ -z "$$fail" ]

# What CI runs for every push, as one step per prerequisite in
# .github/workflows/ci.yml; run it before considering a change done.
ci: fmt clippy license-check test

# --- Install ------------------------------------------------------------------
#
# The install targets are sliced by what a system needs:
#
#   install-lib    runtime shared library
#   install-dev    header, dev symlink, pkg-config, codegen, crate source
#   install-tools  demo binaries
#
# `make install` installs all three. To install a subset, invoke the
# slice targets directly.

install: install-lib install-dev install-tools

install-lib: build-lib
	$(INSTALL) -d $(DESTDIR)$(LIBDIR)
	$(INSTALL) -m 0644 $(BUILD_DIR)/$(LIB) $(DESTDIR)$(LIBDIR)/$(LIB_REAL)
	$(PATCHELF) --set-soname $(LIB_SONAME) $(DESTDIR)$(LIBDIR)/$(LIB_REAL)
	ln -sf $(LIB_REAL) $(DESTDIR)$(LIBDIR)/$(LIB_SONAME)

install-dev: install-lib build-bins buildinfo install-pc install-crate
	$(INSTALL) -d $(DESTDIR)$(LIBEXECDIR)/$(HEADER_SUBDIR)
	$(INSTALL) -m 0755 $(BUILD_DIR)/rusty-vessel-codegen $(DESTDIR)$(LIBEXECDIR)/$(HEADER_SUBDIR)/
	$(INSTALL) -d $(DESTDIR)$(INCLUDEDIR)/$(HEADER_SUBDIR)
	$(INSTALL) -m 0644 $(HEADER_SRC) $(DESTDIR)$(INCLUDEDIR)/$(HEADER_SUBDIR)/
	$(INSTALL) -m 0644 $(NET_HEADER_SRC) $(DESTDIR)$(INCLUDEDIR)/$(HEADER_SUBDIR)/
	$(INSTALL) -d $(DESTDIR)$(DOCDIR)/$(HEADER_SUBDIR)
	$(INSTALL) -m 0644 $(BUILD_DIR)/$(BUILDINFO) $(DESTDIR)$(DOCDIR)/$(HEADER_SUBDIR)/
	ln -sf $(LIB_SONAME) $(DESTDIR)$(LIBDIR)/$(LIB)

install-tools: build-demos
	$(INSTALL) -d $(DESTDIR)$(BINDIR)
	$(INSTALL) -m 0755 $(BUILD_DIR)/demo-client $(DESTDIR)$(BINDIR)/
	$(INSTALL) -m 0755 $(BUILD_DIR)/demo-server $(DESTDIR)$(BINDIR)/

install-pc:
	$(INSTALL) -d $(DESTDIR)$(PCDIR)
	sed -e 's|@PREFIX@|$(PREFIX)|g' \
	    -e 's|@LIBDIR@|$(LIBDIR)|g' \
	    -e 's|@LIBEXECDIR@|$(LIBEXECDIR)|g' \
	    -e 's|@INCLUDEDIR@|$(INCLUDEDIR)|g' \
	    -e 's|@DATADIR@|$(DATADIR)|g' \
	    -e 's|@VERSION@|$(VERSION)|g' \
	    -e 's|@SOMAJOR@|$(SOMAJOR)|g' \
	    rusty-vessel.pc.in > $(DESTDIR)$(PCDIR)/$(PC)
	chmod 0644 $(DESTDIR)$(PCDIR)/$(PC)

install-crate: build-crate
	$(INSTALL) -d $(DESTDIR)$(DATADIR)/$(HEADER_SUBDIR)
	tar -xzf $(CRATE_FILE) -C $(DESTDIR)$(DATADIR)/$(HEADER_SUBDIR)

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/demo-client \
	      $(DESTDIR)$(BINDIR)/demo-server
	rm -f $(DESTDIR)$(LIBEXECDIR)/$(HEADER_SUBDIR)/rusty-vessel-codegen
	rmdir $(DESTDIR)$(LIBEXECDIR)/$(HEADER_SUBDIR) 2>/dev/null || true
	rm -f $(DESTDIR)$(LIBDIR)/$(LIB) \
	      $(DESTDIR)$(LIBDIR)/$(LIB_SONAME) \
	      $(DESTDIR)$(LIBDIR)/$(LIB_REAL)
	rm -f $(DESTDIR)$(INCLUDEDIR)/$(HEADER_SUBDIR)/$(notdir $(HEADER_SRC))
	rm -f $(DESTDIR)$(INCLUDEDIR)/$(HEADER_SUBDIR)/$(notdir $(NET_HEADER_SRC))
	rmdir $(DESTDIR)$(INCLUDEDIR)/$(HEADER_SUBDIR) 2>/dev/null || true
	rm -f $(DESTDIR)$(DOCDIR)/$(HEADER_SUBDIR)/$(BUILDINFO)
	rmdir $(DESTDIR)$(DOCDIR)/$(HEADER_SUBDIR) 2>/dev/null || true
	rm -f $(DESTDIR)$(PCDIR)/$(PC)
	rm -rf $(DESTDIR)$(DATADIR)/$(HEADER_SUBDIR)/$(CRATE)
	rmdir $(DESTDIR)$(DATADIR)/$(HEADER_SUBDIR) 2>/dev/null || true

# --- Cleanup ------------------------------------------------------------------

clean:
	$(CARGO) clean
