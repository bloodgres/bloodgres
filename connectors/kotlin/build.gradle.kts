import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    kotlin("jvm") version "2.0.21"
    `java-library`
    `maven-publish`
}

group = "dev.bloodgres"
version = "0.1.0"

repositories {
    mavenCentral()
}

java {
    sourceCompatibility = JavaVersion.VERSION_11
    targetCompatibility = JavaVersion.VERSION_11
    withSourcesJar()
}

kotlin {
    compilerOptions {
        jvmTarget.set(JvmTarget.JVM_11)
        freeCompilerArgs.add("-Xjsr305=strict")
    }
}

dependencies {
    // Zero runtime dependencies required by dev.bloodgres.Bloodgres.
    // Optional compile-only integrations for JUnit 5, JDBC, Ktor, Exposed, jOOQ, and Spring Boot:
    compileOnly("org.junit.jupiter:junit-jupiter-api:5.11.3")
    compileOnly("org.postgresql:postgresql:42.7.4")
    compileOnly("com.zaxxer:HikariCP:5.1.0")
    compileOnly("io.ktor:ktor-server-core-jvm:3.0.1")
    compileOnly("org.jetbrains.exposed:exposed-core:0.56.0")
    compileOnly("org.jetbrains.exposed:exposed-jdbc:0.56.0")
    compileOnly("org.jooq:jooq:3.19.15")
    compileOnly("org.springframework.boot:spring-boot-starter-test:3.3.5")

    testImplementation(kotlin("test"))
    testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
    testImplementation("org.postgresql:postgresql:42.7.4")
}

tasks.test {
    useJUnitPlatform()
}

publishing {
    publications {
        create<MavenPublication>("maven") {
            from(components["java"])
            artifactId = "bloodgres-kotlin"
        }
    }
}
