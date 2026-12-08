#!/bin/sh
# The fixed test certificates of webfetch.rs (REQ-WEB-012). Made once with OpenSSL; run again to make
# new ones: sh make.sh (in this folder). Expiry: 36500 days. Only the DER files are used.
set -e
d=36500
ext=$(mktemp)
trap 'rm -f "$ext" ./*.pem ./*.key ./*.csr ./*.srl' EXIT
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout ca.key -out ca.pem -days $d \
    -subj "/CN=sjurygg test CA" -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign"
leaf() { # name SAN
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout "$1.key" -out "$1.csr" -subj "/CN=$2"
    printf 'subjectAltName=DNS:%s\nbasicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n' "$2" > "$ext"
    openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -days $d -extfile "$ext" -out "$1.pem"
    openssl x509 -in "$1.pem" -outform der -out "$1.der"
    openssl pkcs8 -topk8 -nocrypt -in "$1.key" -outform der -out "$1.key.der"
}
leaf good web.test
leaf wrong other.test
openssl x509 -in ca.pem -outform der -out ca.der
# Self-signed, with the right name.
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -keyout self.key -out self.pem -days $d \
    -subj "/CN=web.test" -addext "subjectAltName=DNS:web.test" -addext "extendedKeyUsage=serverAuth"
openssl x509 -in self.pem -outform der -out self.der
openssl pkcs8 -topk8 -nocrypt -in self.key -outform der -out self.key.der
