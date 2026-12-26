#!/bin/sh
# Make the demo signing CA and the demo SSH key pair under the cache directory. Both are
# throwaway keys for a local demo; they never go into the repository.
set -eu

cache=${DEMO_CACHE:-$HOME/.cache/linux-update-demo}
ca=$cache/demo-ca
ssh=$cache/ssh

umask 077

if [ -e "$ca/signer.cert.pem" ]; then
  echo "Demo CA exists in $ca, keeping it"
else
  mkdir -p "$ca"
  cat >"$ca/signer.ext" <<EOF
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
EOF

  openssl req -x509 \
    -newkey rsa:3072 \
    -noenc \
    -keyout "$ca/ca.key.pem" \
    -out "$ca/ca.cert.pem" \
    -days 3650 \
    -subj "/O=Update Demo/CN=Update Demo CA" \
    -config /dev/null \
    -addext "basicConstraints = critical, CA:TRUE, pathlen:0" \
    -addext "keyUsage = critical, keyCertSign, cRLSign" \
    -addext "subjectKeyIdentifier = hash"

  openssl req -new \
    -newkey rsa:3072 \
    -noenc \
    -keyout "$ca/signer.key.pem" \
    -out "$ca/signer.csr.pem" \
    -subj "/O=Update Demo/CN=Update Demo Signer 1" \
    -config /dev/null

  openssl x509 -req \
    -in "$ca/signer.csr.pem" \
    -CA "$ca/ca.cert.pem" \
    -CAkey "$ca/ca.key.pem" \
    -CAcreateserial \
    -out "$ca/signer.cert.pem" \
    -days 3650 \
    -extfile "$ca/signer.ext"

  rm "$ca/signer.csr.pem"
  # The certificates are public; BitBake reads them as the build user
  chmod 644 "$ca/ca.cert.pem" "$ca/signer.cert.pem"
  openssl verify -CAfile "$ca/ca.cert.pem" "$ca/signer.cert.pem"
fi

if [ -e "$ssh/demo_ed25519" ]; then
  echo "Demo SSH key exists in $ssh, keeping it"
else
  mkdir -p "$ssh"
  ssh-keygen -q -t ed25519 -N "" -C "update-demo" -f "$ssh/demo_ed25519"
fi
