Test-only certificates, made with openssl for the server inside these tests.
server.der is valid for 127.0.0.1 and localhost, and signed by ca.der.
The CA's private key was deleted, and nothing outside the tests trusts it.
Never add ca.der to a trust store.
